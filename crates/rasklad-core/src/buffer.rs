use crate::classifier::{classify_with_variant, Decision, DecisionReason};
use crate::config::{AppProfile, FieldState, RaskladConfig};
use crate::keymap::{decode_strokes_with_variant, KeyStroke, Layout, PhysicalKey, RuVariant};
use crate::undo::{UndoManager, UndoSnapshot};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Action returned by `Engine` to the platform input layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineAction {
    /// Let the physical key pass through normally.
    Pass,
    /// Hold the trigger, switch layout (if `target_layout != current_layout`),
    /// erase `backspaces` chars, emit replacement strokes/text, then emit `trigger`.
    Replace(ReplacementPlan),
    /// Revert the previous Space-triggered replacement back to original word and layout.
    Undo(UndoPlan),
    /// Manual hotkey was pressed with no active word buffer -> convert current text selection.
    ConvertSelection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacementPlan {
    pub backspaces: usize,
    pub target_layout: Layout,
    pub switch_layout: bool,
    pub replacement_strokes: Vec<KeyStroke>,
    pub replacement_text: String,
    pub trigger: Option<PhysicalKey>,
    pub toggle_capslock: bool,
    pub reason: Option<DecisionReason>,
    pub is_manual: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoPlan {
    pub backspaces: usize,
    pub target_layout: Layout,
    pub restore_strokes: Vec<KeyStroke>,
    pub restore_text: String,
    pub trigger: Option<PhysicalKey>,
    pub toggle_capslock: bool,
    pub persist_ignore_word: Option<String>,
    /// Lowercase source word associated with this Undo, used to apply deferred
    /// `auto_learn_on_undo` learning only after async confirmation (e.g. Linux helper).
    pub undo_word: Option<String>,
}

/// Outcome returned by `Engine::confirm_undo_learning` when an async platform layer confirms
/// that an Undo replacement completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoLearnOutcome {
    None,
    SessionIgnored(String),
    PromotedToPersistent(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModifierState {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub capslock: bool,
}

/// Platform-agnostic state machine shared by Linux and Windows agents.
pub struct Engine {
    config: RaskladConfig,
    persistent_ignore: HashSet<String>,
    undo: UndoManager,
    layout: Layout,
    ru_variant: RuVariant,
    profile: AppProfile,
    field_state: FieldState,
    focus_epoch: u64,
    can_hold_enter: bool,
    paused: bool,
    skip_next_word_after_manual_switch: bool,
    buffer: Vec<KeyStroke>,
    /// Set once a single token exceeds the 48-char limit; ignores subsequent printable chars until delimiter.
    buffer_overflowed: bool,
    /// Preserved last completed word (before a single Space) so manual hotkey can still fix it.
    last_word: Vec<KeyStroke>,
    last_word_had_space: bool,
    /// Double-Shift detector state.
    shift_tap_armed: Option<PhysicalKey>,
    last_shift_tap: Option<(PhysicalKey, Instant)>,
    total_corrections: u64,
    /// Tracks a word newly promoted to persistent ignore by the most recent `try_build_undo`
    /// so `rollback_unconfirmed_undo` can cleanly revert premature learning.
    last_undo_added_persistent: Option<String>,
    /// When true (async helper IPC on Linux), `try_build_undo` does NOT apply `auto_learn_on_undo`
    /// until `confirm_undo_learning` is called after helper confirmation (`applied == true`).
    defer_undo_learning: bool,
}

impl Engine {
    pub fn new(config: RaskladConfig, initial_layout: Layout, can_hold_enter: bool) -> Self {
        let persistent_ignore = config.ignore_set();
        Self {
            config,
            persistent_ignore,
            undo: UndoManager::default(),
            layout: initial_layout,
            ru_variant: RuVariant::RussianPc,
            profile: AppProfile::General,
            field_state: FieldState::Unknown,
            focus_epoch: 1,
            can_hold_enter,
            paused: false,
            skip_next_word_after_manual_switch: false,
            buffer: Vec::with_capacity(32),
            buffer_overflowed: false,
            last_word: Vec::with_capacity(32),
            last_word_had_space: false,
            shift_tap_armed: None,
            last_shift_tap: None,
            total_corrections: 0,
            last_undo_added_persistent: None,
            defer_undo_learning: false,
        }
    }

    pub fn set_defer_undo_learning(&mut self, defer: bool) {
        self.defer_undo_learning = defer;
    }

    pub fn is_session_ignored(&self, word: &str) -> bool {
        self.undo.is_session_ignored(&word.trim().to_lowercase())
    }

    pub fn seed_prior_undo_words<I: IntoIterator<Item = String>>(&mut self, words: I) {
        self.undo.seed_prior_undo_words(words);
    }

    pub fn undo_once_words(&self) -> Vec<String> {
        self.undo.undo_once_words()
    }

    pub fn config(&self) -> &RaskladConfig {
        &self.config
    }

    /// Hot-reload live configuration (e.g. after `IgnoreActiveApp` or `ReloadConfig`).
    pub fn update_config(&mut self, config: RaskladConfig, current_app: Option<&str>) {
        self.persistent_ignore = config.ignore_set();
        self.profile = config.profile_for_app(current_app);
        self.config = config;
        if self.is_paused() || self.profile == AppProfile::Disabled {
            self.clear_all_buffers();
        }
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn ru_variant(&self) -> RuVariant {
        self.ru_variant
    }

    pub fn set_ru_variant(&mut self, variant: RuVariant) {
        if self.ru_variant != variant {
            self.ru_variant = variant;
            self.clear_all_buffers();
        }
    }

    pub fn profile(&self) -> AppProfile {
        self.profile
    }

    pub fn field_state(&self) -> FieldState {
        self.field_state
    }

    pub fn focus_epoch(&self) -> u64 {
        self.focus_epoch
    }

    pub fn is_paused(&self) -> bool {
        self.paused || !self.config.enabled
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if paused {
            self.clear_all_buffers();
        }
    }

    pub fn total_corrections(&self) -> u64 {
        self.total_corrections
    }

    pub fn add_session_ignore(&mut self, word: &str) {
        self.undo.add_session_ignore(word.trim().to_lowercase());
    }

    pub fn add_persistent_ignore(&mut self, word: &str) {
        let w = word.trim().to_lowercase();
        if !w.is_empty() {
            self.persistent_ignore.insert(w.clone());
            if !self
                .config
                .ignore_words
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&w))
            {
                self.config.ignore_words.push(w);
            }
        }
    }

    pub fn set_layout(&mut self, layout: Layout, manual: bool) {
        if self.layout != layout {
            self.layout = layout;
            self.clear_all_buffers();
            if manual && self.config.respect_manual_switch {
                self.skip_next_word_after_manual_switch = true;
            }
        }
    }

    pub fn set_focus(&mut self, app_id: Option<&str>, field_state: FieldState) {
        self.focus_epoch = self.focus_epoch.wrapping_add(1);
        self.profile = self.config.profile_for_app(app_id);
        self.field_state = field_state;
        self.clear_all_buffers();
        self.skip_next_word_after_manual_switch = false;
    }

    pub fn set_field_state(&mut self, field_state: FieldState) {
        if self.field_state != field_state {
            self.field_state = field_state;
            if !self.is_accumulation_allowed() {
                self.clear_all_buffers();
            }
        }
    }

    /// Call on mouse clicks, touch events, or foreign synthetic input.
    pub fn on_pointer_or_external_reset(&mut self) {
        self.clear_all_buffers();
        if self.config.strict_password_guard {
            self.field_state = FieldState::Unknown;
        }
    }

    pub fn clear_all_buffers(&mut self) {
        self.buffer.clear();
        self.buffer_overflowed = false;
        self.last_word.clear();
        self.last_word_had_space = false;
        self.undo.invalidate();
        self.shift_tap_armed = None;
        self.last_shift_tap = None;
    }

    /// Roll back an unconfirmed replacement (e.g. helper rejected an expired `hold_id` or aborted
    /// BEFORE emitting any keystrokes) so Undo cannot later revert a replacement that never happened!
    pub fn rollback_unconfirmed_replacement(&mut self, layout_before: Layout) {
        self.layout = layout_before;
        self.total_corrections = self.total_corrections.saturating_sub(1);
        self.clear_all_buffers();
    }

    /// Handle a replacement that aborted mid-burst AFTER at least one Backspace / replacement key
    /// was already emitted: never arm Undo, clear buffers, decrement `total_corrections`, and sync
    /// `layout` to the real OS `actual_layout` instead of blindly reverting to `layout_before`.
    pub fn abort_partial_replacement(&mut self, actual_layout: Layout) {
        self.layout = actual_layout;
        self.total_corrections = self.total_corrections.saturating_sub(1);
        self.clear_all_buffers();
    }

    /// Keep a promoted word in `undo_once_words()` when saving `config.toml` failed, so it is
    /// not dropped from `undo_state.toml` on later saves and can still be promoted after restart.
    pub fn keep_word_in_undo_once(&mut self, word: &str) {
        self.undo.keep_in_undo_once(word);
    }

    /// Commit deferred `auto_learn_on_undo` learning AFTER an async platform layer (Linux helper)
    /// confirms that the Undo replacement actually applied (`applied == true` / `Completed`).
    pub fn confirm_undo_learning(&mut self, word: Option<&str>) -> UndoLearnOutcome {
        self.undo.clear_last_taken();
        if !self.config.auto_learn_on_undo {
            return UndoLearnOutcome::None;
        }
        let Some(raw) = word else {
            return UndoLearnOutcome::None;
        };
        let norm = raw.trim().to_lowercase();
        if norm.is_empty() {
            return UndoLearnOutcome::None;
        }
        if self.undo.apply_confirmed_undo_learning(&norm) {
            self.add_persistent_ignore(&norm);
            UndoLearnOutcome::PromotedToPersistent(norm)
        } else {
            UndoLearnOutcome::SessionIgnored(norm)
        }
    }

    /// Roll back an unconfirmed Undo (e.g. unheld key, TIS mismatch, or aborted injection):
    /// restores `layout_before` and reverts premature session/persistent ignore learning WITHOUT
    /// decrementing `total_corrections`.
    pub fn rollback_unconfirmed_undo(&mut self, layout_before: Layout, restore_snapshot: bool) {
        self.layout = layout_before;
        if let Some(word) = self.last_undo_added_persistent.take() {
            self.persistent_ignore.remove(&word);
            self.config
                .ignore_words
                .retain(|w| !w.eq_ignore_ascii_case(&word));
        }
        self.undo.rollback_last_taken(restore_snapshot);
        if !restore_snapshot {
            self.buffer.clear();
            self.buffer_overflowed = false;
            self.last_word.clear();
            self.last_word_had_space = false;
            self.shift_tap_armed = None;
            self.last_shift_tap = None;
        }
    }

    #[inline]
    fn is_accumulation_allowed(&self) -> bool {
        if self.is_paused() || self.profile == AppProfile::Disabled {
            return false;
        }
        match self.field_state {
            FieldState::Password => false,
            FieldState::Unknown => !self.config.strict_password_guard,
            FieldState::EditableNormal => true,
        }
    }

    /// Process a physical key press event.
    pub fn on_key_down(
        &mut self,
        key: PhysicalKey,
        mods: ModifierState,
        now: Instant,
    ) -> EngineAction {
        // Track pure Shift tap (for optional `double_shift` manual hotkey).
        // Any non-Shift key clears both `shift_tap_armed` AND `last_shift_tap` so
        // `Shift -> letter -> Shift` within 350ms never misfires Double-Shift.
        if matches!(key, PhysicalKey::LeftShift | PhysicalKey::RightShift)
            && !mods.ctrl
            && !mods.alt
            && !mods.meta
        {
            self.shift_tap_armed = Some(key);
            return EngineAction::Pass;
        } else {
            self.shift_tap_armed = None;
            self.last_shift_tap = None;
        }

        // Ignore bare modifiers.
        if key.is_modifier() || key == PhysicalKey::CapsLock {
            return EngineAction::Pass;
        }

        // Check explicit Undo hotkey (`ctrl_shift_z`).
        if self.config.undo_hotkey == "ctrl_shift_z"
            && mods.ctrl
            && mods.shift
            && !mods.alt
            && !mods.meta
            && key == PhysicalKey::Z
        {
            if let Some(plan) = self.try_build_undo(false) {
                return EngineAction::Undo(plan);
            }
            return EngineAction::Pass;
        }

        // Check manual convert hotkey (`pause` or `ctrl_shift_space`).
        if self.is_manual_hotkey_down(key, mods) {
            return self.trigger_manual_convert();
        }

        // Any Ctrl / Alt / Meta shortcut resets the current word & Undo state.
        if mods.ctrl || mods.alt || mods.meta {
            self.clear_all_buffers();
            return EngineAction::Pass;
        }

        // Password field, paused, or disabled app: accumulate NOTHING!
        if !self.is_accumulation_allowed() {
            return EngineAction::Pass;
        }

        match key {
            PhysicalKey::Backspace => {
                // Immediate Backspace after Space auto-replacement triggers Undo!
                if self.config.undo_on_immediate_backspace && self.buffer.is_empty() {
                    if let Some(plan) = self.try_build_undo(true) {
                        return EngineAction::Undo(plan);
                    }
                }
                self.undo.invalidate();
                if self.buffer.pop().is_none() {
                    // User backspaced past start of current word -> cannot trust prior word boundary.
                    self.last_word.clear();
                    self.last_word_had_space = false;
                }
                EngineAction::Pass
            }
            PhysicalKey::Space => self.handle_trigger(PhysicalKey::Space, mods.capslock, now),
            PhysicalKey::Enter => {
                // Always invalidate Undo on Enter (sent messages cannot be undone).
                self.undo.invalidate();
                // Skip modified Enter (e.g. `Shift+Enter` newline in chat) so replaying Enter
                // can never accidentally turn a newline into sending the message!
                if mods.shift {
                    self.buffer.clear();
                    self.buffer_overflowed = false;
                    self.last_word.clear();
                    self.last_word_had_space = false;
                    return EngineAction::Pass;
                }
                let res = self.handle_trigger(PhysicalKey::Enter, mods.capslock, now);
                if matches!(res, EngineAction::Pass) {
                    self.last_word.clear();
                    self.last_word_had_space = false;
                }
                res
            }
            PhysicalKey::Tab | PhysicalKey::Escape | PhysicalKey::Navigation => {
                self.clear_all_buffers();
                EngineAction::Pass
            }
            k if k.is_printable() => {
                self.undo.invalidate();
                self.last_word.clear();
                self.last_word_had_space = false;
                if self.buffer_overflowed {
                    return EngineAction::Pass;
                }
                if self.buffer.len() < 48 {
                    self.buffer
                        .push(KeyStroke::new(k, mods.shift, mods.capslock));
                } else {
                    self.buffer.clear();
                    self.buffer_overflowed = true;
                }
                EngineAction::Pass
            }
            _ => {
                self.clear_all_buffers();
                EngineAction::Pass
            }
        }
    }

    /// Process a physical key release event (used for `double_shift` manual hotkey).
    pub fn on_key_up(&mut self, key: PhysicalKey, now: Instant) -> EngineAction {
        if self.config.manual_hotkey == "double_shift"
            && matches!(key, PhysicalKey::LeftShift | PhysicalKey::RightShift)
            && self.shift_tap_armed == Some(key)
        {
            self.shift_tap_armed = None;
            if let Some((prev_key, prev_time)) = self.last_shift_tap {
                if prev_key == key && now.duration_since(prev_time) <= Duration::from_millis(350) {
                    self.last_shift_tap = None;
                    return self.trigger_manual_convert();
                }
            }
            self.last_shift_tap = Some((key, now));
        }
        EngineAction::Pass
    }

    fn is_manual_hotkey_down(&self, key: PhysicalKey, mods: ModifierState) -> bool {
        match self.config.manual_hotkey.as_str() {
            "pause" => key == PhysicalKey::Pause && !mods.ctrl && !mods.alt && !mods.meta,
            "ctrl_shift_space" => {
                key == PhysicalKey::Space && mods.ctrl && mods.shift && !mods.alt && !mods.meta
            }
            _ => false,
        }
    }

    fn handle_trigger(
        &mut self,
        trigger: PhysicalKey,
        capslock_at_trigger: bool,
        now: Instant,
    ) -> EngineAction {
        // Any delimiter invalidates a prior Undo snapshot so `ghbdtn -> Space -> Space -> Backspace`
        // can never delete into the wrong offset!
        self.undo.invalidate();
        let was_overflowed = std::mem::replace(&mut self.buffer_overflowed, false);
        let strokes = std::mem::take(&mut self.buffer);
        if was_overflowed || strokes.is_empty() {
            self.last_word.clear();
            self.last_word_had_space = false;
            return EngineAction::Pass;
        }

        // Save completed word for manual hotkey if trigger is Space.
        if trigger == PhysicalKey::Space {
            self.last_word = strokes.clone();
            self.last_word_had_space = true;
        } else {
            self.last_word.clear();
            self.last_word_had_space = false;
        }

        // Respect manual switch for the immediately following word.
        if self.skip_next_word_after_manual_switch {
            self.skip_next_word_after_manual_switch = false;
            return EngineAction::Pass;
        }

        // Check app profile + trigger policy.
        let trigger_allowed = match (self.profile, trigger) {
            (AppProfile::Disabled | AppProfile::ManualOnly, _) => false,
            (AppProfile::General, PhysicalKey::Space) => self.config.trigger_on_space,
            (AppProfile::General, PhysicalKey::Enter) => false,
            (AppProfile::ChatBrowser, PhysicalKey::Space) => self.config.trigger_on_space,
            (AppProfile::ChatBrowser, PhysicalKey::Enter) => {
                self.config.trigger_on_enter_in_chats && self.can_hold_enter
            }
            _ => false,
        };
        if !trigger_allowed {
            return EngineAction::Pass;
        }

        let mut session_set = HashSet::new();
        let src_lower =
            decode_strokes_with_variant(&strokes, self.layout, self.ru_variant).to_lowercase();
        if self.undo.is_session_ignored(&src_lower) {
            session_set.insert(src_lower.clone());
        }

        let decision = classify_with_variant(
            &strokes,
            self.layout,
            self.ru_variant,
            capslock_at_trigger,
            &self.config,
            &self.persistent_ignore,
            &session_set,
        );

        match decision {
            Decision::Keep => EngineAction::Pass,
            Decision::SwitchLayout {
                target_layout,
                replacement_text,
                replacement_strokes,
                toggle_capslock,
                reason,
            } => {
                let original_layout = self.layout;
                self.layout = target_layout;
                self.total_corrections = self.total_corrections.saturating_add(1);
                let char_count = replacement_text.chars().count();
                if trigger == PhysicalKey::Space {
                    self.undo.record(UndoSnapshot {
                        original_strokes: strokes.clone(),
                        original_word_lower: src_lower,
                        original_layout,
                        replaced_char_count: char_count,
                        trigger: Some(trigger),
                        focus_epoch: self.focus_epoch,
                        toggled_capslock: toggle_capslock,
                        created_at: now,
                    });
                    self.last_word = replacement_strokes.clone();
                    self.last_word_had_space = true;
                } else {
                    // Enter sends message -> never record Undo!
                    self.undo.invalidate();
                }
                EngineAction::Replace(ReplacementPlan {
                    backspaces: strokes.len(),
                    target_layout,
                    switch_layout: true,
                    replacement_strokes,
                    replacement_text,
                    trigger: Some(trigger),
                    toggle_capslock,
                    reason: Some(reason),
                    is_manual: false,
                })
            }
            Decision::FixCase {
                replacement_text,
                replacement_strokes,
                toggle_capslock,
                reason,
            } => {
                self.total_corrections = self.total_corrections.saturating_add(1);
                let char_count = replacement_text.chars().count();
                if trigger == PhysicalKey::Space {
                    self.undo.record(UndoSnapshot {
                        original_strokes: strokes.clone(),
                        original_word_lower: src_lower,
                        original_layout: self.layout,
                        replaced_char_count: char_count,
                        trigger: Some(trigger),
                        focus_epoch: self.focus_epoch,
                        toggled_capslock: toggle_capslock,
                        created_at: now,
                    });
                    self.last_word = replacement_strokes.clone();
                    self.last_word_had_space = true;
                } else {
                    self.undo.invalidate();
                }
                EngineAction::Replace(ReplacementPlan {
                    backspaces: strokes.len(),
                    target_layout: self.layout,
                    switch_layout: false,
                    replacement_strokes,
                    replacement_text,
                    trigger: Some(trigger),
                    toggle_capslock,
                    reason: Some(reason),
                    is_manual: false,
                })
            }
        }
    }

    fn trigger_manual_convert(&mut self) -> EngineAction {
        if !self.is_accumulation_allowed() {
            return EngineAction::Pass;
        }
        let (strokes, had_space) = if !self.buffer.is_empty() {
            (std::mem::take(&mut self.buffer), false)
        } else if !self.last_word.is_empty() {
            let had = self.last_word_had_space;
            (std::mem::take(&mut self.last_word), had)
        } else {
            return EngineAction::ConvertSelection;
        };

        let target_layout = self.layout.opposite();
        let replacement_text =
            decode_strokes_with_variant(&strokes, target_layout, self.ru_variant);
        let backspaces = strokes.len() + usize::from(had_space);
        let trigger = if had_space {
            Some(PhysicalKey::Space)
        } else {
            None
        };
        self.layout = target_layout;
        self.last_word = strokes.clone();
        self.last_word_had_space = had_space;
        self.undo.invalidate();
        self.total_corrections = self.total_corrections.saturating_add(1);

        EngineAction::Replace(ReplacementPlan {
            backspaces,
            target_layout,
            switch_layout: true,
            replacement_strokes: strokes,
            replacement_text,
            trigger,
            toggle_capslock: false,
            reason: None,
            is_manual: true,
        })
    }

    fn try_build_undo(&mut self, is_immediate_backspace: bool) -> Option<UndoPlan> {
        self.last_undo_added_persistent = None;
        let (snap, persist_ignore_word) = if self.defer_undo_learning {
            let snap = self
                .undo
                .take_undo_deferred(self.focus_epoch, is_immediate_backspace)?;
            (snap, None)
        } else {
            let (snap, should_persist) = self.undo.take_undo(
                self.focus_epoch,
                is_immediate_backspace,
                self.config.auto_learn_on_undo,
            )?;
            let persist_ignore_word = if should_persist {
                let norm = snap.original_word_lower.trim().to_lowercase();
                let already_persistent = self.persistent_ignore.contains(&norm);
                self.add_persistent_ignore(&norm);
                if !already_persistent && !norm.is_empty() {
                    self.last_undo_added_persistent = Some(norm.clone());
                }
                Some(snap.original_word_lower.clone())
            } else {
                None
            };
            (snap, persist_ignore_word)
        };
        let undo_word =
            (!snap.original_word_lower.is_empty()).then(|| snap.original_word_lower.clone());
        let restore_text = decode_strokes_with_variant(
            &snap.original_strokes,
            snap.original_layout,
            self.ru_variant,
        );
        self.layout = snap.original_layout;
        let extra_trigger = usize::from(snap.trigger.is_some());
        Some(UndoPlan {
            backspaces: snap.replaced_char_count + extra_trigger,
            target_layout: snap.original_layout,
            restore_strokes: snap.original_strokes,
            restore_text,
            trigger: snap.trigger,
            toggle_capslock: snap.toggled_capslock,
            persist_ignore_word,
            undo_word,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_unconfirmed_undo_preserves_counter_and_reverts_ignore_learning() {
        let cfg = RaskladConfig {
            strict_password_guard: false,
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut engine = Engine::new(cfg, Layout::En, false);
        engine.seed_prior_undo_words(["ghbdtn".to_string()]);
        engine.set_focus(Some("notes"), FieldState::EditableNormal);
        let now = Instant::now();
        let plain = ModifierState::default();

        for key in [
            PhysicalKey::G,
            PhysicalKey::H,
            PhysicalKey::B,
            PhysicalKey::D,
            PhysicalKey::T,
            PhysicalKey::N,
        ] {
            assert_eq!(engine.on_key_down(key, plain, now), EngineAction::Pass);
        }
        let act = engine.on_key_down(PhysicalKey::Space, plain, now);
        assert!(matches!(act, EngineAction::Replace(_)));
        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);

        // Trigger immediate Backspace Undo, then roll it back as unconfirmed!
        let layout_before_undo = engine.layout();
        let undo_act = engine.on_key_down(PhysicalKey::Backspace, plain, now);
        assert!(matches!(undo_act, EngineAction::Undo(_)));
        engine.rollback_unconfirmed_undo(layout_before_undo, false);

        assert_eq!(engine.layout(), Layout::Ru);
        assert_eq!(engine.total_corrections(), 1);
        assert!(!engine.config().ignore_words.iter().any(|w| w == "ghbdtn"));
        assert!(!engine.undo.is_session_ignored("ghbdtn"));
        assert_eq!(engine.undo_once_words(), vec!["ghbdtn".to_string()]);
    }

    #[test]
    fn deferred_undo_learning_only_applies_after_explicit_confirmation() {
        let cfg = RaskladConfig {
            strict_password_guard: false,
            auto_learn_on_undo: true,
            ..Default::default()
        };
        let mut engine = Engine::new(cfg, Layout::En, true);
        engine.set_defer_undo_learning(true);
        engine.set_focus(Some("notes"), FieldState::EditableNormal);
        let now = Instant::now();
        let plain = ModifierState::default();

        for key in [
            PhysicalKey::G,
            PhysicalKey::H,
            PhysicalKey::B,
            PhysicalKey::D,
            PhysicalKey::T,
            PhysicalKey::N,
        ] {
            assert_eq!(engine.on_key_down(key, plain, now), EngineAction::Pass);
        }
        assert!(matches!(
            engine.on_key_down(PhysicalKey::Space, plain, now),
            EngineAction::Replace(_)
        ));
        let undo_plan = match engine.on_key_down(PhysicalKey::Backspace, plain, now) {
            EngineAction::Undo(p) => p,
            other => panic!("expected Undo, got {other:?}"),
        };
        // Nothing learned before confirmation!
        assert!(!engine.is_session_ignored("ghbdtn"));
        assert!(engine.undo_once_words().is_empty());
        assert_eq!(undo_plan.undo_word.as_deref(), Some("ghbdtn"));

        // Confirming applies first-Undo learning.
        assert_eq!(
            engine.confirm_undo_learning(undo_plan.undo_word.as_deref()),
            UndoLearnOutcome::SessionIgnored("ghbdtn".into())
        );
        assert!(engine.is_session_ignored("ghbdtn"));
        assert_eq!(engine.undo_once_words(), vec!["ghbdtn".to_string()]);
    }
}
