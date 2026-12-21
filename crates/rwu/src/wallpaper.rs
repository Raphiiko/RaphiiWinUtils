//! The wallpaper library, presets and hidden monitors, stored under `wallpapers` in the data
//! directory. Everything here blocks, so call it from a blocking thread.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard},
    time::UNIX_EPOCH,
};

use anyhow::Result;
use indexmap::IndexMap;
use regex::Regex;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    logger::Logger,
    types::{RequestError, write_atomic},
    win::wallpaper::{self as desktop, Applied, Failed, MonitorInfo},
};

const MAX_NAME_LENGTH: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Assignment {
    pub monitor_id: String,
    /// Library file name, never a path.
    pub file: String,
    pub crop: CropRect,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryEntry {
    pub file: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyResult {
    pub applied: Vec<Applied>,
    pub errors: Vec<Failed>,
    pub skipped: Vec<String>,
}

/// Windows refused a wallpaper call; the control API answers it with a 502.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DesktopError(String);

impl DesktopError {
    fn wrap(error: anyhow::Error) -> Self {
        Self(format!("{error:#}"))
    }
}

type Apply = fn(&Path, &Path, &[Assignment]) -> Result<(Vec<Applied>, Vec<Failed>)>;

pub struct WallpaperService {
    log: Logger,
    root: PathBuf,
    /// Changes read, modify and replace whole files.
    changes: Mutex<()>,
    apply: Apply,
}

impl WallpaperService {
    pub fn new(data_dir: PathBuf, log: &Logger) -> Self {
        let service = Self {
            log: log.child("wallpaper"),
            root: data_dir.join("wallpapers"),
            changes: Mutex::default(),
            apply: desktop::apply,
        };
        for dir in [service.library_dir(), service.cache_dir()] {
            if let Err(error) = std::fs::create_dir_all(&dir) {
                service.log.error(
                    "Could not create a wallpaper directory",
                    json!({"dir": dir, "error": error.to_string()}),
                );
            }
        }
        service
    }

    /// Applies with a stand-in for Windows.
    #[cfg(test)]
    pub fn with_apply(data_dir: PathBuf, apply: Apply) -> Self {
        Self {
            apply,
            ..Self::new(data_dir, &Logger::stderr())
        }
    }

    pub fn list_monitors(&self) -> Result<Vec<MonitorInfo>> {
        Ok(desktop::list_monitors().map_err(DesktopError::wrap)?)
    }

    /// Monitors never to target. Windows reports mirrored duplicates as normal displays, so they
    /// can only be remembered.
    pub fn list_hidden(&self) -> Vec<String> {
        match self.read_json("hidden-monitors.json") {
            Some(Value::Array(ids)) => ids
                .iter()
                .filter_map(|id| id.as_str().map(Into::into))
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn set_hidden(&self, input: &Value) -> Result<Vec<String>> {
        let invalid = || invalid("Expected an array of monitor ids");
        let mut ids: Vec<String> = Vec::new();
        for id in input.as_array().ok_or_else(invalid)? {
            let id = id.as_str().ok_or_else(invalid)?;
            if !ids.iter().any(|known| known == id) {
                ids.push(id.into());
            }
        }
        let _guard = self.lock();
        self.write_json("hidden-monitors.json", &ids)?;
        self.log
            .info("Hidden monitor list updated", json!({"hidden": ids.len()}));
        Ok(ids)
    }

    pub fn list_library(&self) -> Result<Vec<LibraryEntry>> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(self.library_dir())? {
            let entry = entry?;
            let file = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata()?;
            if meta.is_file() && library_name(&file).is_ok() {
                files.push(LibraryEntry {
                    file,
                    size_bytes: meta.len(),
                    modified_ms: meta.modified()?.duration_since(UNIX_EPOCH)?.as_millis() as u64,
                });
            }
        }
        files.sort_by_cached_key(|entry| entry.file.to_lowercase());
        Ok(files)
    }

    /// The image and its content type.
    pub fn read_image(&self, name: &str) -> Result<(Vec<u8>, &'static str)> {
        let file = library_name(name)?;
        let content_type = match extension(&file).as_str() {
            "png" => "image/png",
            "bmp" => "image/bmp",
            _ => "image/jpeg",
        };
        Ok((std::fs::read(self.library_dir().join(file))?, content_type))
    }

    pub fn add_image(&self, name: Option<&str>, bytes: &[u8]) -> Result<LibraryEntry> {
        if bytes.is_empty() {
            return Err(invalid("Uploaded file was empty").into());
        }
        let file = library_name(name.ok_or_else(|| invalid("File name must be a string"))?)?;
        let path = self.library_dir().join(&file);
        let _guard = self.lock();
        write_atomic(&path, bytes)?;
        let size_bytes = bytes.len() as u64;
        self.log.info(
            "Wallpaper added to library",
            json!({"file": file, "sizeBytes": size_bytes}),
        );
        Ok(LibraryEntry {
            file,
            size_bytes,
            modified_ms: UNIX_EPOCH.elapsed()?.as_millis() as u64,
        })
    }

    pub fn remove_image(&self, name: &str) -> Result<String> {
        let file = library_name(name)?;
        std::fs::remove_file(self.existing(&file)?)?;
        self.log
            .info("Wallpaper removed from library", json!({"file": file}));
        Ok(file)
    }

    /// What `apply` last put on the desktop.
    pub fn list_current(&self) -> Vec<Assignment> {
        let Some(value) = self.read_json("current.json") else {
            return Vec::new();
        };
        parse_assignments(&value).unwrap_or_else(|error| {
            self.log.warn(
                "Ignoring unreadable current wallpaper state",
                json!({"error": error.to_string()}),
            );
            Vec::new()
        })
    }

    pub fn list_presets(&self) -> IndexMap<String, Vec<Assignment>> {
        let mut presets = IndexMap::new();
        let Some(Value::Object(saved)) = self.read_json("presets.json") else {
            return presets;
        };
        for (name, assignments) in &saved {
            match preset_name(name).and_then(|name| Ok((name, parse_assignments(assignments)?))) {
                Ok((name, assignments)) => {
                    presets.insert(name, assignments);
                }
                Err(error) => self.log.warn(
                    "Dropping invalid wallpaper preset",
                    json!({"name": name, "error": error.to_string()}),
                ),
            }
        }
        presets
    }

    pub fn save_preset(&self, name: &str, assignments: &Value) -> Result<String> {
        let name = preset_name(name)?;
        let assignments = parse_assignments(assignments)?;
        let monitors = assignments.len();
        let _guard = self.lock();
        let mut presets = self.list_presets();
        presets.insert(name.clone(), assignments);
        self.write_json("presets.json", &presets)?;
        self.log.info(
            "Wallpaper preset saved",
            json!({"preset": name, "monitors": monitors}),
        );
        Ok(name)
    }

    pub fn apply(&self, assignments: &Value) -> Result<ApplyResult> {
        let requested = parse_assignments(assignments)?;
        let hidden: HashSet<String> = self.list_hidden().into_iter().collect();
        let (skipped, assignments): (Vec<_>, Vec<_>) = requested
            .into_iter()
            .partition(|assignment| hidden.contains(&assignment.monitor_id));
        if assignments.is_empty() {
            return Err(invalid("Every assignment targets a hidden monitor").into());
        }
        for assignment in &assignments {
            self.existing(&assignment.file)?;
        }

        let _guard = self.lock();
        let (applied, errors) = (self.apply)(&self.library_dir(), &self.cache_dir(), &assignments)
            .map_err(DesktopError::wrap)?;
        let landed: Vec<_> = assignments
            .iter()
            .filter(|a| applied.iter().any(|done| done.monitor_id == a.monitor_id))
            .collect();
        if !landed.is_empty() {
            self.write_json("current.json", &landed)?;
        }
        self.log.info(
            "Wallpapers applied",
            json!({
                "applied": applied.len(),
                "reused": applied.iter().filter(|done| done.reused).count(),
                "skipped": skipped.len(),
                "errors": errors
            }),
        );
        Ok(ApplyResult {
            applied,
            errors,
            skipped: skipped.into_iter().map(|a| a.monitor_id).collect(),
        })
    }

    fn library_dir(&self) -> PathBuf {
        self.root.join("library")
    }

    fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    fn existing(&self, file: &str) -> Result<PathBuf> {
        let path = self.library_dir().join(file);
        if !path.exists() {
            return Err(invalid(format!("Library file not found: {file}")).into());
        }
        Ok(path)
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_json(&self, name: &str) -> Option<Value> {
        let text = std::fs::read_to_string(self.root.join(name)).ok()?;
        serde_json::from_str(&text)
            .inspect_err(|error| {
                self.log.warn(
                    "Ignoring unreadable wallpaper file",
                    json!({"file": name, "error": error.to_string()}),
                );
            })
            .ok()
    }

    fn write_json(&self, name: &str, value: &impl Serialize) -> Result<()> {
        write_atomic(
            &self.root.join(name),
            format!("{}\n", serde_json::to_string_pretty(value)?),
        )
    }
}

fn invalid(message: impl Into<String>) -> RequestError {
    RequestError::Wallpaper(message.into())
}

/// Names arrive over HTTP and become paths under the library directory, so only an allow-list
/// passes. A leading directory is dropped, because some browsers send one.
fn library_name(name: &str) -> Result<String, RequestError> {
    static ALLOWED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9 ._-]+$").unwrap());
    static RESERVED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(con|prn|aux|nul|com\d|lpt\d)$").unwrap());

    let base = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
    let unsupported = || invalid(format!("Unsupported wallpaper file name: {name}"));
    let dot = base
        .rfind('.')
        .filter(|&dot| dot > 0)
        .ok_or_else(unsupported)?;
    if base.len() > MAX_NAME_LENGTH || !ALLOWED.is_match(base) || base.contains("..") {
        return Err(unsupported());
    }
    if !["png", "jpg", "jpeg", "bmp"].contains(&extension(base).as_str()) {
        return Err(invalid(format!("Unsupported wallpaper file type: {name}")));
    }
    if RESERVED.is_match(&base[..dot]) {
        return Err(invalid(format!("Reserved Windows device name: {name}")));
    }
    Ok(base.into())
}

fn extension(file: &str) -> String {
    file.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
}

fn preset_name(name: &str) -> Result<String, RequestError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LENGTH {
        return Err(invalid("Preset name must be 1-120 characters"));
    }
    Ok(name.into())
}

fn parse_assignments(input: &Value) -> Result<Vec<Assignment>, RequestError> {
    let entries = input
        .as_array()
        .filter(|entries| !entries.is_empty())
        .ok_or_else(|| invalid("Expected a non-empty assignments array"))?;
    let mut assignments: Vec<Assignment> = Vec::new();
    for entry in entries {
        let monitor_id = entry["monitorId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid("Each assignment needs a monitorId"))?;
        if assignments.iter().any(|a| a.monitor_id == monitor_id) {
            return Err(invalid(format!(
                "Duplicate assignment for monitor {monitor_id}"
            )));
        }
        let file = entry["file"]
            .as_str()
            .ok_or_else(|| invalid("File name must be a string"))?;
        let crop = &entry["crop"];
        assignments.push(Assignment {
            monitor_id: monitor_id.into(),
            file: library_name(file)?,
            crop: CropRect {
                x: crop_value(crop, "x", 0)?,
                y: crop_value(crop, "y", 0)?,
                width: crop_value(crop, "width", 1)?,
                height: crop_value(crop, "height", 1)?,
            },
        });
    }
    Ok(assignments)
}

fn crop_value(crop: &Value, key: &str, min: u32) -> Result<u32, RequestError> {
    let value = to_number(&crop[key]).round();
    if !value.is_finite() || value < f64::from(min) {
        return Err(invalid(format!("crop.{key} must be an integer >= {min}")));
    }
    Ok(value as u32)
}

/// Accepts a number or a numeric string; anything else is NaN.
pub fn to_number(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().unwrap_or(f64::NAN),
        Value::String(text) => text.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rejected<T>(result: Result<T>) -> bool {
        result.is_err_and(|error| error.downcast_ref::<RequestError>().is_some())
    }

    fn assignment(monitor: &str) -> Value {
        json!({"monitorId": monitor, "file": "a.png",
            "crop": {"x": 0, "y": 0, "width": 5, "height": 5}})
    }

    #[test]
    fn accepts_plain_image_file_names() {
        assert_eq!(library_name("Sunset 01.jpg").unwrap(), "Sunset 01.jpg");
        assert_eq!(library_name("  a_b-c.PNG  ").unwrap(), "a_b-c.PNG");
        assert_eq!(
            library_name("C:/Users/me/Pictures/wall.png").unwrap(),
            "wall.png"
        );
    }

    #[test]
    fn rejects_names_that_could_escape_the_library() {
        let long = format!("{}.png", "x".repeat(200));
        for name in [
            "../../config.json",
            "..\\config.json",
            "C:\\Windows\\win.ini",
            "no-extension",
            ".png",
            "wall.exe",
            "con.png",
            "quote\".png",
            "a..png",
            "a.png:stream",
            "",
            &long,
        ] {
            assert!(library_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn rounds_crop_values() {
        let parsed = parse_assignments(&json!([{"monitorId": "MON1", "file": "a.png",
            "crop": {"x": 10.4, "y": 0, "width": 1920.6, "height": "1080"}}]))
        .unwrap();
        let crop = CropRect {
            x: 10,
            y: 0,
            width: 1921,
            height: 1080,
        };
        assert_eq!(
            parsed,
            [Assignment {
                monitor_id: "MON1".into(),
                file: "a.png".into(),
                crop
            }]
        );
    }

    #[test]
    fn rejects_malformed_assignments() {
        let with_crop = |crop: Value| json!([{"monitorId": "MON1", "file": "a.png", "crop": crop}]);
        for payload in [
            json!([]),
            json!("nope"),
            json!([null]),
            json!([{"file": "a.png", "crop": {"x": 0, "y": 0, "width": 1, "height": 1}}]),
            json!([{"monitorId": "MON1", "file": 42}]),
            with_crop(json!({"x": -1, "y": 0, "width": 1, "height": 1})),
            with_crop(json!({"x": 0, "y": 0, "width": 0, "height": 1})),
            with_crop(json!({"x": 0, "y": 0, "width": "wide", "height": 1})),
            with_crop(json!(null)),
            json!([assignment("MON1"), assignment("MON1")]),
        ] {
            assert!(parse_assignments(&payload).is_err(), "{payload}");
        }
    }

    #[test]
    fn trims_preset_names_and_rejects_empty_ones() {
        assert_eq!(preset_name("  Night  ").unwrap(), "Night");
        assert!(preset_name("   ").is_err());
    }

    #[test]
    fn keeps_valid_presets_next_to_broken_ones() {
        let dir = tempfile::tempdir().unwrap();
        let service = WallpaperService::new(dir.path().into(), &Logger::stderr());
        assert!(service.list_presets().is_empty());
        std::fs::write(
            dir.path().join("wallpapers/presets.json"),
            json!({"Good": [assignment("a")], "Bad": []}).to_string(),
        )
        .unwrap();
        service
            .save_preset(" New ", &json!([assignment("b")]))
            .unwrap();
        assert_eq!(
            service.list_presets().keys().collect::<Vec<_>>(),
            ["Good", "New"]
        );
    }

    #[test]
    fn applies_to_visible_monitors_and_remembers_what_landed() {
        let dir = tempfile::tempdir().unwrap();
        let service = WallpaperService::with_apply(dir.path().into(), |_, _, assignments| {
            assert_eq!(assignments.len(), 2);
            let applied = Applied {
                monitor_id: "a".into(),
                path: "x.png".into(),
                reused: false,
                width: 1,
                height: 1,
            };
            let failed = Failed {
                monitor_id: "b".into(),
                error: "gone".into(),
            };
            Ok((vec![applied], vec![failed]))
        });
        let plan = json!([assignment("a"), assignment("b"), assignment("h")]);
        assert!(rejected(service.apply(&plan)), "the file is missing");
        service.add_image(Some("a.png"), b"x").unwrap();
        service.set_hidden(&json!(["h", "h"])).unwrap();
        let result = service.apply(&plan).unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "applied": [{"monitorId": "a", "path": "x.png", "reused": false, "width": 1, "height": 1}],
                "errors": [{"monitorId": "b", "error": "gone"}],
                "skipped": ["h"]
            })
        );
        assert_eq!(service.list_current().len(), 1);
        assert_eq!(service.list_current()[0].monitor_id, "a");
        assert!(rejected(service.apply(&json!([assignment("h")]))));
    }
}
