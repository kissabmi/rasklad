use crate::keymap::{KeyStroke, Layout, PhysicalKey};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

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
        self.undo_counts
            .iter()
            .filter(|(_, &v)| v == 1)
            .map(|(k, _)| k.clone())
            .collect()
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
        if auto_learn && !word_lower.is_empty() {
            self.session_ignored.insert(word_lower.clone());
            let count = self.undo_counts.entry(word_lower.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count >= 2 {
                persist = true;
            }
        }
        self.last_taken = Some(UndoTakeRollback {
            snapshot: snap.clone(),
            word_lower,
            was_session_ignored,
            prev_undo_count,
        });
        Some((snap, persist))
    }

    /// Undo the side effects of the most recent `take_undo` when the platform layer could not
    /// actually execute the Undo (e.g. unheld key, TIS mismatch, or focus change).
    pub fn rollback_last_taken(&mut self, restore_snapshot: bool) {
        let Some(rec) = self.last_taken.take() else {
            return;
        };
        if !rec.word_lower.is_empty() {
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
