//! What the Admin page can change and a restart must not forget: `settings.json` in the data folder, checked every
//! time it is read or written, and `audit.jsonl` beside it, one line for every change made.

use crate::detect::Limits;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The version of `settings.json`. A file from a newer Vigil is refused instead of being half understood.
pub const FORMAT: u32 = 1;

/// How long and how much is kept. A limit left out falls back to the command line's (`--max-traces`,
/// `--max-disk-mb`); with no age limit, runs are kept until one of the other two is reached.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retention {
    pub max_age_hours: Option<u64>,
    pub max_runs: Option<usize>,
    pub max_disk_mb: Option<u64>,
}

impl Retention {
    pub fn validate(&self) -> Result<(), String> {
        let within = |name: &str, value: Option<u64>, most: u64, unit: &str| match value {
            Some(v) if v == 0 || v > most => Err(format!("{name} must be between 1 and {most} {unit}, got {v}")),
            _ => Ok(()),
        };
        within("max_age_hours", self.max_age_hours, 87_600, "hours")?;
        within("max_runs", self.max_runs.map(|v| v as u64), 50_000_000, "runs")?;
        within("max_disk_mb", self.max_disk_mb, 4_000_000, "MB")
    }
}

/// A key the ingest endpoint accepts. The key itself is shown once, when it is made, and is not kept: what is stored
/// is its SHA-256 digest and its last four characters, enough to tell keys apart on the Admin page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngestKey {
    pub id: String,
    pub name: String,
    /// SHA-256 of the key, as 64 hexadecimal characters.
    pub hash: String,
    pub hint: String,
    pub created_ms: u64,
}

/// The most ingest keys one server keeps.
pub const MOST_KEYS: usize = 100;

/// A name someone can tell a key by: 1 to 60 characters, none of them control characters, with no space around it.
pub fn key_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.chars().count() > 60 || name != name.trim() || name.chars().any(char::is_control) {
        return Err("a key needs a name of 1 to 60 characters".into());
    }
    Ok(())
}

/// Where new critical issues are announced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alerts {
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub format: u32,
    pub retention: Retention,
    /// Absent until someone saves the detectors, so that the defaults of a newer version still reach an older folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detectors: Option<Limits>,
    /// While this is empty, and no `--key` was given, ingest is open.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ingest_keys: Vec<IngestKey>,
    /// Absent while alerts are off, as they are until someone gives an address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alerts: Option<Alerts>,
}

impl Default for Settings {
    fn default() -> Self {
        Self { format: FORMAT, retention: Retention::default(), detectors: None, ingest_keys: Vec::new(), alerts: None }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<(), String> {
        if self.format == 0 || self.format > FORMAT {
            return Err(format!("it is settings format {}, and this Vigil reads format {FORMAT}", self.format));
        }
        self.retention.validate()?;
        if self.ingest_keys.len() > MOST_KEYS {
            return Err(format!("at most {MOST_KEYS} ingest keys are kept, and this holds {}", self.ingest_keys.len()));
        }
        for (index, key) in self.ingest_keys.iter().enumerate() {
            key_name(&key.name)?;
            if key.id.is_empty() || self.ingest_keys[..index].iter().any(|earlier| earlier.id == key.id) {
                return Err(format!("ingest key \"{}\" has no id of its own", key.name));
            }
            if crate::keys::digest(&key.hash).is_none() {
                return Err(format!("ingest key \"{}\" has no usable hash", key.name));
            }
        }
        if let Some(alerts) = &self.alerts {
            crate::alerts::address(&alerts.url).map_err(|e| format!("alerts: {e}"))?;
        }
        self.detectors.as_ref().map(Limits::validate).unwrap_or(Ok(()))
    }

    /// Reads the data folder's settings. No file means nothing has been changed yet; a file that cannot be read or
    /// does not pass the checks is an error naming it, because running on guessed settings would be worse than not starting.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join("settings.json");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let settings: Self = serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        settings.validate().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(settings)
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        self.validate()?;
        let path = dir.join("settings.json");
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomically(&path, &text).map_err(|e| format!("could not save {}: {e}", path.display()))
    }
}

/// Writes a file so that a reader, or a crash, sees the old contents or the new and never a mixture: the text goes to
/// a temporary file beside it, is forced to disk, and is then renamed over the original.
pub fn write_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    let temporary = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(temporary, path)?;
    if let Some(dir) = path.parent() {
        crate::wal::sync_folder(dir);
    }
    Ok(())
}

/// One change made through the admin API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at_ms: u64,
    /// What was changed, such as `detectors.update` or `prices.reset`.
    pub action: String,
    /// The change in words. Never a secret.
    pub detail: String,
}

/// The record of admin changes: appended to `audit.jsonl` as they happen, the most recent kept in memory for the page.
pub struct Audit {
    path: PathBuf,
    recent: VecDeque<Entry>,
}

/// How many entries are kept. The file is cut back to this many once it holds twice as many.
const KEPT: usize = 1_000;

impl Audit {
    pub fn open(dir: &Path) -> Self {
        let path = dir.join("audit.jsonl");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        // A line cut short by a crash, or edited by hand into something else, is skipped; the rest still counts.
        let all: Vec<Entry> = text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect();
        let lines = text.lines().count();
        // A last line cut short must not have the next entry written onto the end of it.
        if !text.is_empty() && !text.ends_with('\n') {
            let _ = std::fs::OpenOptions::new().append(true).open(&path).and_then(|mut file| file.write_all(b"\n"));
        }
        let recent: VecDeque<Entry> = all.into_iter().rev().take(KEPT).rev().collect();
        if lines > KEPT * 2 {
            let kept: String = recent.iter().filter_map(|e| serde_json::to_string(e).ok()).map(|line| line + "\n").collect();
            if let Err(error) = write_atomically(&path, &kept) {
                eprintln!("vigil: could not shorten {}: {error}", path.display());
            }
        }
        Self { path, recent }
    }

    pub fn record(&mut self, at_ms: u64, action: &str, detail: String) {
        let entry = Entry { at_ms, action: action.to_string(), detail };
        let line = serde_json::to_string(&entry).unwrap_or_default() + "\n";
        let written = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).and_then(|mut file| {
            file.write_all(line.as_bytes())?;
            file.sync_data()
        });
        // The change itself has been made; an audit line that could not be written should not pass unseen.
        if let Err(error) = written {
            eprintln!("vigil: could not write to {}: {error}", self.path.display());
        }
        self.recent.push_back(entry);
        if self.recent.len() > KEPT {
            self.recent.pop_front();
        }
    }

    /// The newest entries, newest first.
    pub fn latest(&self, limit: usize) -> Vec<Entry> {
        self.recent.iter().rev().take(limit).cloned().collect()
    }
}

/// Lists the fields that differ between two settings of the same shape as "name: old → new", for the audit trail.
pub fn changes<T: Serialize>(old: &T, new: &T) -> String {
    let (old, new) = (serde_json::to_value(old).unwrap_or_default(), serde_json::to_value(new).unwrap_or_default());
    let show = |value: Option<&serde_json::Value>| match value {
        None | Some(serde_json::Value::Null) => "none".to_string(),
        Some(serde_json::Value::Bool(on)) => if *on { "on" } else { "off" }.to_string(),
        Some(other) => other.to_string(),
    };
    let mut out = Vec::new();
    if let (Some(old), Some(new)) = (old.as_object(), new.as_object()) {
        for (name, value) in new {
            if old.get(name) != Some(value) {
                out.push(format!("{name}: {} → {}", show(old.get(name)), show(Some(value))));
            }
        }
    }
    if out.is_empty() { "saved with no change".into() } else { out.join(", ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("vigil-settings-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn settings_are_read_back_as_they_were_saved() {
        let dir = scratch("round");
        assert_eq!(Settings::load(&dir).unwrap(), Settings::default(), "no file means nothing has been changed");
        let settings = Settings {
            retention: Retention { max_age_hours: Some(72), max_runs: Some(5_000), max_disk_mb: None },
            detectors: Some(Limits { loop_repeats: 5, cost_enabled: false, ..Limits::default() }),
            ..Settings::default()
        };
        settings.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir).unwrap(), settings);
        assert!(!dir.join("settings.tmp").exists(), "the temporary file is renamed into place");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settings_that_do_not_pass_the_checks_are_neither_saved_nor_loaded() {
        let dir = scratch("bad");
        let good = Settings { retention: Retention { max_runs: Some(10), ..Retention::default() }, ..Settings::default() };
        good.save(&dir).unwrap();
        // Refused on the way out: the file still holds the last good settings.
        for bad in [
            Settings { retention: Retention { max_runs: Some(0), ..Retention::default() }, ..Settings::default() },
            Settings { retention: Retention { max_age_hours: Some(0), ..Retention::default() }, ..Settings::default() },
            Settings { retention: Retention { max_disk_mb: Some(u64::MAX), ..Retention::default() }, ..Settings::default() },
            Settings { detectors: Some(Limits { loop_repeats: 0, ..Limits::default() }), ..Settings::default() },
            Settings { format: FORMAT + 1, ..Settings::default() },
        ] {
            assert!(bad.save(&dir).is_err(), "{bad:?}");
            assert_eq!(Settings::load(&dir).unwrap(), good);
        }
        // Refused on the way in, with the file named.
        for text in [
            "{not json",
            r#"{"format": 1, "retention": {"max_runs": 0}}"#,
            r#"{"format": 1, "detectors": {"loop_repeats": 1}}"#,
            r#"{"format": 1, "detectors": {"cost_usd": -1}}"#,
            r#"{"format": 2}"#,
            r#"{"format": 1, "retentoin": {}}"#,
            r#"{"format": 1, "retention": {"max_runs": "many"}}"#,
        ] {
            std::fs::write(dir.join("settings.json"), text).unwrap();
            let error = Settings::load(&dir).unwrap_err();
            assert!(error.contains("settings.json"), "{text} gave {error}");
        }
        // A file that names only some settings takes the defaults for the rest.
        std::fs::write(dir.join("settings.json"), r#"{"detectors": {"slow_tool_ms": 5000}}"#).unwrap();
        let partial = Settings::load(&dir).unwrap();
        assert_eq!(partial.detectors, Some(Limits { slow_tool_ms: 5_000, ..Limits::default() }));
        assert_eq!((partial.format, partial.retention), (FORMAT, Retention::default()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ingest_keys_are_kept_as_hashes_and_a_damaged_entry_is_refused() {
        let dir = scratch("keys");
        let key = |id: &str, name: &str, hash: &str| IngestKey { id: id.into(), name: name.into(), hash: hash.into(), hint: "9f3c".into(), created_ms: 7 };
        let hash = crate::keys::hex(&crate::keys::sha256(b"vgl_secret"));
        let settings = Settings { ingest_keys: vec![key("k1", "production exporter", &hash)], ..Settings::default() };
        settings.save(&dir).unwrap();
        assert_eq!(Settings::load(&dir).unwrap(), settings);
        assert!(!std::fs::read_to_string(dir.join("settings.json")).unwrap().contains("vgl_secret"));
        for bad in [
            vec![key("k1", "a", &hash), key("k1", "b", &hash)],
            vec![key("", "a", &hash)],
            vec![key("k1", "", &hash)],
            vec![key("k1", " padded ", &hash)],
            vec![key("k1", "a", "not a hash")],
            vec![key("k1", "a", &hash[..60])],
            (0..=MOST_KEYS).map(|i| key(&format!("k{i}"), "a", &hash)).collect(),
        ] {
            assert!(Settings { ingest_keys: bad, ..Settings::default() }.save(&dir).is_err());
        }
        assert_eq!(Settings::load(&dir).unwrap(), settings);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_audit_trail_survives_a_restart_and_a_damaged_line() {
        let dir = scratch("audit");
        let mut audit = Audit::open(&dir);
        audit.record(1, "detectors.update", "loop_repeats: 3 → 5".into());
        audit.record(2, "prices.reset", "back to the built-in table".into());
        std::fs::OpenOptions::new().append(true).open(dir.join("audit.jsonl")).unwrap().write_all(b"{\"at_ms\": 3, \"act").unwrap();
        let mut audit = Audit::open(&dir);
        assert_eq!(audit.latest(10).iter().map(|e| e.action.as_str()).collect::<Vec<_>>(), ["prices.reset", "detectors.update"]);
        assert_eq!(audit.latest(1).len(), 1);
        audit.record(4, "retention.update", "max_runs: 10 → 20".into());
        assert_eq!(Audit::open(&dir).latest(10).len(), 3, "an entry written after a damaged line is still read back");
        // Past twice what is kept, the file is cut back to the newest entries.
        let lines: String = (0..KEPT * 2 + 5).map(|i| format!("{{\"at_ms\":{i},\"action\":\"a\",\"detail\":\"d\"}}\n")).collect();
        std::fs::write(dir.join("audit.jsonl"), lines).unwrap();
        audit = Audit::open(&dir);
        assert_eq!(audit.latest(1)[0].at_ms, (KEPT * 2 + 4) as u64);
        assert_eq!(std::fs::read_to_string(dir.join("audit.jsonl")).unwrap().lines().count(), KEPT);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changes_are_described_field_by_field() {
        let old = Limits::default();
        let new = Limits { loop_repeats: 5, cost_enabled: false, ..Limits::default() };
        assert_eq!(changes(&old, &new), "cost_enabled: on → off, loop_repeats: 3 → 5");
        assert_eq!(changes(&old, &old), "saved with no change");
        let before = Retention { max_age_hours: None, max_runs: Some(10), max_disk_mb: Some(5) };
        let after = Retention { max_age_hours: Some(24), ..before.clone() };
        assert_eq!(changes(&before, &after), "max_age_hours: none → 24");
    }
}
