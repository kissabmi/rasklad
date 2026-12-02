use crate::keymap::{KeyStroke, Layout, PhysicalKey};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MAX_PERSISTED_UNDO_ONCE_WORDS: usize = 512;
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct PersistedUndoState {
    undo_once_words: Vec<String>,
}

/// Load words that were undone once in a previous session (returns empty Vec if missing/corrupt).
pub fn load_undo_once_words(path: &Path) -> Vec<String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(state) = toml::from_str::<PersistedUndoState>(&raw) else {
        return Vec::new();
    };
    state
        .undo_once_words
        .into_iter()
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .take(MAX_PERSISTED_UNDO_ONCE_WORDS)
        .collect()
}

/// Persist single-Undo words atomically (with `0o600` permissions on Unix) so a second Undo
/// across restarts promotes the word to persistent ignore when `auto_learn_on_undo = true`.
pub fn save_undo_once_words(path: &Path, words: &[String]) -> std::io::Result<()> {
    let mut normalized: Vec<String> = words
        .iter()
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    normalized.sort();
    normalized.dedup();
    normalized.truncate(MAX_PERSISTED_UNDO_ONCE_WORDS);

    if normalized.is_empty() {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let payload = toml::to_string_pretty(&PersistedUndoState {
        undo_once_words: normalized,
    })
    .map_err(std::io::Error::other)?;

    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("undo_state.toml"),
        std::process::id(),
        seq
    );
    let tmp_path = path.with_file_name(tmp_name);
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    if let Err(err) = file.write_all(payload.as_bytes()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    fs::rename(&tmp_path, path)?;
    Ok(())
}

/// Single-step reversible snapshot kept strictly in RAM (never logged to disk).
#[derive(Debug, Clone)]
pub struct UndoSnapshot {
    pub original_strokes: Vec<KeyStroke>,
    pub original_word_lower: String,
    pub original_layout: Layout,
    pub replaced_char_count: usize,
    pub trigger: Option<PhysicalKey>,
    pub focus_epoch: u64,
    pub toggled_capslock: bool,
    pub created_at: Instant,
}

#[derive(Debug, Clone)]
struct UndoTakeRollback {
    snapshot: UndoSnapshot,
    word_lower: String,
    was_session_ignored: bool,
    prev_undo_count: Option<u8>,
    applied_learning: bool,
}

/// Manages single-step Undo and automatic ignore-list learning on repeated reverts.
#[derive(Debug)]
pub struct UndoManager {
    last: Option<UndoSnapshot>,
    last_taken: Option<UndoTakeRollback>,
    session_ignored: HashSet<String>,
    undo_counts: HashMap<String, u8>,
    immediate_window: Duration,
}

impl Default for UndoManager {
    fn default() -> Self {
        Self::new(Duration::from_secs(5))
    }
}

impl UndoManager {
    pub fn new(immediate_window: Duration) -> Self {
        Self {
            last: None,
            last_taken: None,
            session_ignored: HashSet::new(),
            undo_counts: HashMap::new(),
            immediate_window,
        }
    }

    pub fn record(&mut self, snapshot: UndoSnapshot) {
        self.last = Some(snapshot);
        self.last_taken = None;
    }

    /// Invalidate pending Undo (must be called on Enter, focus change, navigation, mouse click, etc.).
    pub fn invalidate(&mut self) {
        self.last = None;
    }

    pub fn clear_last_taken(&mut self) {
        self.last_taken = None;
    }

    pub fn is_session_ignored(&self, word_lower: &str) -> bool {
        self.session_ignored.contains(word_lower)
    }

    pub fn add_session_ignore(&mut self, word_lower: String) {
        if !word_lower.is_empty() {
            self.session_ignored.insert(word_lower);
        }
    }

    /// Pre-seed words that were undone in a previous session so a second Undo across sessions
    /// promotes the word to persistent ignore.
    pub fn seed_prior_undo_words<I: IntoIterator<Item = String>>(&mut self, words: I) {
        for w in words {
            let norm = w.trim().to_lowercase();
            if !norm.is_empty() {
                self.undo_counts.entry(norm).or_insert(1);
            }
        }
    }

    pub fn undo_once_words(&self) -> Vec<String> {
        let mut words: Vec<String> = self
            .undo_counts
            .iter()
            .filter(|(_, &v)| v == 1)
            .map(|(k, _)| k.clone())
            .collect();
        words.sort();
        words
    }

    /// Check whether an immediate Backspace or explicit Undo hotkey should revert the last replacement.
    /// Returns `(snapshot, should_persist_ignore)`.
    /// First Undo adds the word to `session_ignored`; undoing the same word again in a subsequent
    /// session (or after re-enabling) promotes it to persistent ignore.
    pub fn take_undo(
        &mut self,
        focus_epoch: u64,
        is_immediate_backspace: bool,
        auto_learn: bool,
    ) -> Option<(UndoSnapshot, bool)> {
        self.take_undo_with_mode(focus_epoch, is_immediate_backspace, auto_learn, false)
    }

    /// Variant of `take_undo` for asynchronous input layers (e.g. Linux `rasklad-helper` IPC):
    /// consumes the snapshot WITHOUT applying `session_ignored` / `undo_counts` learning until
    /// `apply_confirmed_undo_learning` is called upon helper confirmation (`applied == true`).
    pub fn take_undo_deferred(
        &mut self,
        focus_epoch: u64,
        is_immediate_backspace: bool,
    ) -> Option<UndoSnapshot> {
        self.take_undo_with_mode(focus_epoch, is_immediate_backspace, false, true)
            .map(|(snap, _)| snap)
    }

    /// Commit `auto_learn_on_undo` side effects AFTER the platform layer confirms the Undo
    /// replacement actually applied. Returns `true` if the word reached count >= 2 and should
    /// be promoted to persistent ignore.
    pub fn apply_confirmed_undo_learning(&mut self, word_lower: &str) -> bool {
        let norm = word_lower.trim().to_lowercase();
        if norm.is_empty() {
            return false;
        }
        self.session_ignored.insert(norm.clone());
        let count = self.undo_counts.entry(norm).or_insert(0);
        *count = count.saturating_add(1);
        *count >= 2
    }

    /// Keep `word_lower` in `undo_once_words()` (count = 1) when persisting the promoted word
    /// into `config.toml` failed, so a subsequent save of `undo_state.toml` does not lose it.
    pub fn keep_in_undo_once(&mut self, word_lower: &str) {
        let norm = word_lower.trim().to_lowercase();
        if !norm.is_empty() {
            self.undo_counts.insert(norm, 1);
        }
    }

    fn take_undo_with_mode(
        &mut self,
        focus_epoch: u64,
        is_immediate_backspace: bool,
        auto_learn: bool,
        deferred: bool,
    ) -> Option<(UndoSnapshot, bool)> {
        let snap = self.last.as_ref()?;
        if snap.focus_epoch != focus_epoch {
            self.last = None;
            return None;
        }
        // Never allow Undo of an Enter-triggered replacement (message already sent).
        if snap.trigger == Some(PhysicalKey::Enter) {
            self.last = None;
            return None;
        }
        if is_immediate_backspace && snap.created_at.elapsed() > self.immediate_window {
            self.last = None;
            return None;
        }
        let snap = self.last.take()?;
        let word_lower = snap.original_word_lower.clone();
        let was_session_ignored = self.session_ignored.contains(&word_lower);
        let prev_undo_count = self.undo_counts.get(&word_lower).copied();
        let mut persist = false;
        let mut applied_learning = false;
        if !deferred && auto_learn && !word_lower.is_empty() {
            self.session_ignored.insert(word_lower.clone());
            let count = self.undo_counts.entry(word_lower.clone()).or_insert(0);
            *count = count.saturating_add(1);
            applied_learning = true;
            if *count >= 2 {
                persist = true;
            }
        }
        self.last_taken = Some(UndoTakeRollback {
            snapshot: snap.clone(),
            word_lower,
            was_session_ignored,
            prev_undo_count,
            applied_learning,
        });
        Some((snap, persist))
    }

    /// Undo the side effects of the most recent `take_undo` when the platform layer could not
    /// actually execute the Undo (e.g. unheld key, TIS mismatch, or focus change).
    pub fn rollback_last_taken(&mut self, restore_snapshot: bool) {
        let Some(rec) = self.last_taken.take() else {
            return;
        };
        if rec.applied_learning && !rec.word_lower.is_empty() {
            if !rec.was_session_ignored {
                self.session_ignored.remove(&rec.word_lower);
            }
            match rec.prev_undo_count {
                Some(prev) => {
                    self.undo_counts.insert(rec.word_lower, prev);
                }
                None => {
                    self.undo_counts.remove(&rec.word_lower);
                }
            }
        }
        if restore_snapshot {
            self.last = Some(rec.snapshot);
        } else {
            self.last = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_undo_once_words_roundtrip_and_cleanup() {
        let dir = std::env::temp_dir().join(format!(
            "rasklad-undo-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("undo_state.toml");
        assert!(load_undo_once_words(&path).is_empty());

        save_undo_once_words(
            &path,
            &["  GHBDTN ".into(), "rfr".into(), "ghbdtn".into(), "".into()],
        )
        .unwrap();
        assert_eq!(
            load_undo_once_words(&path),
            vec!["ghbdtn".to_string(), "rfr".to_string()]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "undo_state.toml must be created with 0o600");
        }

        // Saving empty slice removes stale state file cleanly.
        save_undo_once_words(&path, &[]).unwrap();
        assert!(!path.exists());
        assert!(load_undo_once_words(&path).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
