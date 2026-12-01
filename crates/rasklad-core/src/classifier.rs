use crate::config::RaskladConfig;
use crate::keymap::{
    decode_strokes_with_variant, is_cyrillic_letter, KeyStroke, Layout, RuVariant,
};
use crate::model::LanguageModels;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionReason {
    DictionaryMatch,
    RareCollisionOverride,
    NgramHighConfidence,
    OptInTwoLetter,
    ContractionMatch,
    HyphenatedMatch,
    DoubleCapsFix,
    InvertedCapsLockFix,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Keep,
    SwitchLayout {
        target_layout: Layout,
        replacement_text: String,
        replacement_strokes: Vec<KeyStroke>,
        toggle_capslock: bool,
        reason: DecisionReason,
    },
    FixCase {
        replacement_text: String,
        replacement_strokes: Vec<KeyStroke>,
        toggle_capslock: bool,
        reason: DecisionReason,
    },
}

const CONTRACTIONS: &[&str] = &[
    "don't",
    "can't",
    "won't",
    "isn't",
    "aren't",
    "wasn't",
    "weren't",
    "hasn't",
    "haven't",
    "hadn't",
    "doesn't",
    "didn't",
    "wouldn't",
    "couldn't",
    "shouldn't",
    "mustn't",
    "ain't",
    "i'm",
    "i've",
    "i'd",
    "i'll",
    "it's",
    "it'll",
    "it'd",
    "he's",
    "he'll",
    "he'd",
    "she's",
    "she'll",
    "she'd",
    "we're",
    "we've",
    "we'll",
    "we'd",
    "you're",
    "you've",
    "you'll",
    "you'd",
    "they're",
    "they've",
    "they'll",
    "they'd",
    "that's",
    "that'll",
    "there's",
    "here's",
    "what's",
    "who's",
    "where's",
    "when's",
    "why's",
    "how's",
    "let's",
    "y'all",
    "o'clock",
];

/// Evaluate a recorded word's physical keystrokes in `current_layout` (PC Russian variant).
/// `capslock_at_trigger` reflects the live CapsLock state when the delimiter was pressed.
pub fn classify(
    strokes: &[KeyStroke],
    current_layout: Layout,
    capslock_at_trigger: bool,
    config: &RaskladConfig,
    persistent_ignore: &HashSet<String>,
    session_ignore: &HashSet<String>,
) -> Decision {
    classify_with_variant(
        strokes,
        current_layout,
        RuVariant::RussianPc,
        capslock_at_trigger,
        config,
        persistent_ignore,
        session_ignore,
    )
}

/// Evaluate a recorded word's physical keystrokes using the active Russian layout variant
/// (`RussianPc` for Linux/Windows/macOS `RussianWin`, `RussianApple` for macOS `Russian`).
#[allow(clippy::too_many_arguments)]
pub fn classify_with_variant(
    strokes: &[KeyStroke],
    current_layout: Layout,
    ru_variant: RuVariant,
    capslock_at_trigger: bool,
    config: &RaskladConfig,
    persistent_ignore: &HashSet<String>,
    session_ignore: &HashSet<String>,
) -> Decision {
    if strokes.is_empty() || strokes.len() > 48 {
        return Decision::Keep;
    }

    let models = LanguageModels::global();
    let source_raw = decode_strokes_with_variant(strokes, current_layout, ru_variant);
    let source_lower = source_raw.to_lowercase();

    if persistent_ignore.contains(&source_lower) || session_ignore.contains(&source_lower) {
        return Decision::Keep;
    }

    let target_layout = current_layout.opposite();
    let target_raw = decode_strokes_with_variant(strokes, target_layout, ru_variant);
    let target_lower = target_raw.to_lowercase();

    if persistent_ignore.contains(&target_lower) || session_ignore.contains(&target_lower) {
        return Decision::Keep;
    }

    // 1. Check hard structural safety guards first (digits, URLs, paths, code tokens).
    if has_hard_code_or_url_markers(&source_raw, &target_raw, current_layout, models) {
        return Decision::Keep;
    }

    // 2. Check direction enablement.
    let dir_enabled = match (current_layout, target_layout) {
        (Layout::En, Layout::Ru) => config.auto_switch_en_to_ru,
        (Layout::Ru, Layout::En) => config.auto_switch_ru_to_en,
        _ => false,
    };

    if dir_enabled {
        // Split off leading/trailing punctuation that is NOT a letter in EITHER layout
        // (e.g. `!`, `?`, `/`, `Shift+7`, `(`, `)`, `"`, so `беру` (`KEY_COMMA`='б') is never
        // mistaken for `,the`, while `ltkf&` -> `дела?` and `ghbdtn/` -> `привет.` work cleanly).
        let (lead, end) = neutral_punct_bounds(strokes, current_layout, target_layout, ru_variant);
        if end > lead {
            let core_strokes = &strokes[lead..end];
            let src_core = decode_strokes_with_variant(core_strokes, current_layout, ru_variant);
            let dst_core = decode_strokes_with_variant(core_strokes, target_layout, ru_variant);
            let src_core_lower = src_core.to_lowercase();
            let dst_core_lower = dst_core.to_lowercase();

            if !persistent_ignore.contains(&src_core_lower)
                && !session_ignore.contains(&src_core_lower)
            {
                if let Some(reason) = should_switch_core(
                    &src_core,
                    &src_core_lower,
                    &dst_core,
                    &dst_core_lower,
                    current_layout,
                    target_layout,
                    config,
                    models,
                ) {
                    let (final_strokes, toggle_capslock) = apply_case_fixes_to_strokes(
                        strokes,
                        lead,
                        end,
                        target_layout,
                        ru_variant,
                        capslock_at_trigger,
                        config,
                        models,
                    );
                    let final_text =
                        decode_strokes_with_variant(&final_strokes, target_layout, ru_variant);
                    return Decision::SwitchLayout {
                        target_layout,
                        replacement_text: final_text,
                        replacement_strokes: final_strokes,
                        toggle_capslock,
                        reason,
                    };
                }
            }
        }
    }

    // 3. Even when layout stays the same, check accidental Double-Caps or Inverted CapsLock.
    let (lead, end) = target_punct_bounds(strokes, current_layout, ru_variant);
    if end > lead {
        if let Some((fixed_strokes, toggle_capslock, reason)) = try_in_place_case_fix(
            strokes,
            lead,
            end,
            current_layout,
            ru_variant,
            capslock_at_trigger,
            config,
            models,
        ) {
            let replacement_text =
                decode_strokes_with_variant(&fixed_strokes, current_layout, ru_variant);
            return Decision::FixCase {
                replacement_text,
                replacement_strokes: fixed_strokes,
                toggle_capslock,
                reason,
            };
        }
    }

    Decision::Keep
}

fn has_hard_code_or_url_markers(
    source: &str,
    target: &str,
    current_layout: Layout,
    models: &LanguageModels,
) -> bool {
    // Digits inside a token -> code, version, password, numbers -> never auto-convert.
    if source.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }
    // Obvious URL / email / path / shell / code symbols.
    if source.contains("://")
        || source.contains('@')
        || source.contains('\\')
        || source.contains('_')
        || source.contains('=')
        || source.contains('+')
        || source.contains('*')
        || source.contains('<')
        || source.contains('>')
        || source.contains('|')
        || source.starts_with('/')
        || source.starts_with("--")
        || source.starts_with('#')
        || source.starts_with('$')
        || source.starts_with('~')
    {
        return true;
    }
    let src_lower = source.to_lowercase();
    if src_lower.starts_with("http")
        || src_lower.starts_with("www.")
        || src_lower.starts_with("ftp")
    {
        return true;
    }

    // Dotfile / filename / domain protection (`main.rs`, `.env`, `google.com`):
    // Allow through ONLY if the full RU decode is a genuine high-frequency Russian word
    // (e.g. `k.,k.` -> `люблю`, `.vjh` -> `юмор`).
    if current_layout == Layout::En && source.contains('.') {
        let target_is_pure_ru_word = target.chars().all(is_cyrillic_letter)
            && models.ru_word_weight(target).unwrap_or(0) >= 250;
        if !target_is_pure_ru_word {
            // Check if this looks like `name.ext` or `.dotfile` (ASCII letters around `.`).
            if source.starts_with('.') {
                return true;
            }
            let parts: Vec<&str> = source.split('.').collect();
            if parts.len() >= 2
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()))
            {
                return true;
            }
        }
    }

    // Internal camelCase protection (`getUserId`, `camelCase`, `iPhone`, `macOS`).
    // Explicitly exempt inverted CapsLock (`hELLO` / `пРИВЕТ`: lower followed by ALL upper).
    is_internal_camel_case(source)
}

fn is_internal_camel_case(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 3 {
        return false;
    }
    // Check if there is a lowercase -> uppercase transition followed later by a lowercase char
    // OR an uppercase -> lowercase -> uppercase transition (`MyApp`, `MacOS`).
    let mut saw_lower = false;
    let mut saw_upper_after_lower = false;
    for &ch in &chars {
        if ch.is_lowercase() {
            if saw_upper_after_lower {
                return true; // e.g. `getUser`, `iPhone`, `macOS`
            }
            saw_lower = true;
        } else if ch.is_uppercase() && saw_lower {
            saw_upper_after_lower = true;
        }
    }
    // Also catch `getID` (at least 2 leading lowercase letters followed by uppercase).
    chars.len() >= 4
        && chars[0].is_lowercase()
        && chars[1].is_lowercase()
        && chars[2..].iter().any(|c| c.is_uppercase())
}

/// Find `(lead, end)` slice bounds excluding leading/trailing punctuation that is NOT a letter
/// in either `src_layout` or `dst_layout` (protects Russian words starting/ending with `б/ю/ж/э/х/ъ/ё`
/// like `беру` -> `,the`, while still stripping neutral punctuation like `!`, `?`/`&`, `.`/`/`, `(` `)`).
fn neutral_punct_bounds(
    strokes: &[KeyStroke],
    src_layout: Layout,
    dst_layout: Layout,
    ru_variant: RuVariant,
) -> (usize, usize) {
    let is_neutral_punct = |s: KeyStroke| -> bool {
        if s.key.is_letter_in_variant(src_layout, ru_variant)
            || s.key.is_letter_in_variant(dst_layout, ru_variant)
        {
            return false;
        }
        matches!(
            s.to_char_with_variant(dst_layout, ru_variant),
            Some(
                '!' | '?'
                    | '.'
                    | ','
                    | ':'
                    | ';'
                    | '"'
                    | '\''
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '«'
                    | '»'
                    | '—'
            )
        )
    };
    let mut lead = 0usize;
    while lead < strokes.len() && is_neutral_punct(strokes[lead]) {
        lead += 1;
    }
    let mut end = strokes.len();
    while end > lead && is_neutral_punct(strokes[end - 1]) {
        end -= 1;
    }
    (lead, end)
}

/// Find `(lead, end)` slice bounds excluding leading/trailing punctuation in `layout`.
fn target_punct_bounds(
    strokes: &[KeyStroke],
    layout: Layout,
    ru_variant: RuVariant,
) -> (usize, usize) {
    let is_target_punct = |s: KeyStroke| -> bool {
        if s.key.is_letter_in_variant(layout, ru_variant) {
            return false;
        }
        matches!(
            s.to_char_with_variant(layout, ru_variant),
            Some(
                '!' | '?'
                    | '.'
                    | ','
                    | ':'
                    | ';'
                    | '"'
                    | '\''
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '«'
                    | '»'
                    | '—'
            )
        )
    };
    let mut lead = 0usize;
    while lead < strokes.len() && is_target_punct(strokes[lead]) {
        lead += 1;
    }
    let mut end = strokes.len();
    while end > lead && is_target_punct(strokes[end - 1]) {
        end -= 1;
    }
    (lead, end)
}

#[allow(clippy::too_many_arguments)]
fn should_switch_core(
    src_exact: &str,
    src_lower: &str,
    _dst_exact: &str,
    dst_lower: &str,
    src_layout: Layout,
    dst_layout: Layout,
    config: &RaskladConfig,
    models: &LanguageModels,
) -> Option<DecisionReason> {
    let char_len = dst_lower.chars().count();
    if char_len == 0 {
        return None;
    }

    // Never touch explicitly protected acronyms or CLI commands in source layout.
    if models.is_acronym_keep(src_exact) {
        return None;
    }
    if src_layout == Layout::En && models.is_cli_tech_keep(src_lower) {
        return None;
    }
    // English contractions protection in EN & conversion from RU (`вщтэе` -> `don't`).
    if src_layout == Layout::En && CONTRACTIONS.contains(&src_lower) {
        return None;
    }
    if dst_layout == Layout::En && CONTRACTIONS.contains(&dst_lower) {
        let src_valid_ru =
            is_pure_letters(src_lower, Layout::Ru) && models.ru_word_weight(src_lower).is_some();
        if !src_valid_ru {
            return Some(DecisionReason::ContractionMatch);
        }
    }

    // Hyphenated words (`xnj-nj` -> `что-то`, `rfr-nj` -> `как-то`, while protecting `my-app`, `pull-request`).
    if src_lower.contains('-') && !src_lower.starts_with('-') && !src_lower.ends_with('-') {
        return classify_hyphenated(src_lower, dst_lower, src_layout, dst_layout, models);
    }

    // English word with normal EN punctuation:
    // - trailing sentence punctuation (`it.`, `bye.`, `ok,`, `yes;`, `no:`)
    // - matched surrounding delimiters (`'hello'`, `"hello"`, `[test]`)
    // Deliberately does NOT strip lone leading `,` (`,tp`->`без`, `,snm`->`быть`) or trailing `` ` ``
    // (`` to` ``->`ещё`, `` dc` ``->`всё`), which are Russian letters `б`/`ё` and never normal EN punct.
    if src_layout == Layout::En {
        let mut trimmed = src_lower;
        if (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 3)
            || (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 3)
            || (trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 3)
        {
            trimmed = &trimmed[1..trimmed.len() - 1];
        }
        trimmed = trimmed.trim_end_matches(['.', ',', ';', ':']);
        if !trimmed.is_empty()
            && trimmed.len() < src_lower.len()
            && (CONTRACTIONS.contains(&trimmed)
                || models.is_cli_tech_keep(trimmed)
                || (trimmed.chars().all(|c| c.is_ascii_alphabetic())
                    && (trimmed.len() == 1 || models.en_word_weight(trimmed).unwrap_or(0) >= 120)))
        {
            return None;
        }
    }

    // Opt-in safe 2-letter RU words (`yt`->`не`, `lf`->`да`, `yf`->`на`, ...).
    if char_len == 2 {
        if config.convert_safe_two_letter
            && src_layout == Layout::En
            && dst_layout == Layout::Ru
            && models.safe_two_letter_ru(src_lower).is_some()
        {
            return Some(DecisionReason::OptInTwoLetter);
        }
        return None;
    }

    // 1-letter words are never auto-switched.
    if char_len < 3 {
        return None;
    }

    // Target candidate MUST be pure alphabetic letters in target layout!
    if !is_pure_letters(dst_lower, dst_layout) {
        return None;
    }

    // Protect ALL-CAPS short technical acronyms (2..=5 ASCII uppercase letters like `HTTP`, `JSON`, `SQL`, `JWT`, `WASM`)
    // unless source contains non-ASCII-letter chars or target is a top-ranked word with huge margin.
    if src_layout == Layout::En
        && char_len <= 5
        && src_exact.chars().all(|c| c.is_ascii_uppercase())
    {
        // Only allow conversion of ALL-CAPS if user typed something unmistakable like `GHBDTN` (len>=6)
        // or a very common RU word with impossible EN cluster (`RFR` -> `КАК`? Keep 3-5 ALL-CAPS safe!).
        return None;
    }

    let src_is_pure = is_pure_letters(src_lower, src_layout);
    let src_dict = if src_is_pure {
        dict_weight(src_lower, src_layout, models)
    } else {
        None
    };
    let dst_dict = dict_weight(dst_lower, dst_layout, models);

    let (src_ng, src_min_tri) = if src_is_pure {
        ngram_stats(src_lower, src_layout, models)
    } else {
        (-10.0, -14.0)
    };
    let (dst_ng, dst_min_tri) = ngram_stats(dst_lower, dst_layout, models);
    let ng_margin = dst_ng - src_ng;

    // Case 1: Target IS in dictionary, Source is NOT in dictionary.
    if let (Some(dw), None) = (dst_dict, src_dict) {
        if char_len == 3 {
            // Strict 3-letter precision gate:
            // - Top-frequency target words (`как`, `что`, `где`, `тут`, `это`, `вот`, `так`, `нет`, `the`, `and`, `for`, `git`...)
            //   convert whenever source is NOT a dictionary/CLI word and target is phonotactically valid.
            if !src_is_pure && dw >= 300 && dst_ng >= -5.5 {
                return Some(DecisionReason::DictionaryMatch);
            }
            // Top ~350 ultra-common 3-letter words (`тут`, `где`, `как`, `что`, `the`, `and`, ...)
            // when the source is NOT in the 80k/120k dictionary or CLI list.
            if dw >= 680 && dst_ng >= -5.5 {
                return Some(DecisionReason::DictionaryMatch);
            }
            if dw >= 580 && dst_ng >= -5.4 && (ng_margin >= 0.35 || src_ng <= -4.4) {
                return Some(DecisionReason::DictionaryMatch);
            }
            if dw >= 500 && dst_ng >= -5.0 && (ng_margin >= 0.95 || src_ng <= -4.7) {
                return Some(DecisionReason::DictionaryMatch);
            }
            return None;
        }
        // Length >= 4: any real dictionary word (`dw >= 50`) converts if source is clearly wrong-layout.
        if !src_is_pure && dw >= 50 && dst_ng >= -5.6 {
            return Some(DecisionReason::DictionaryMatch);
        }
        if dw >= 400
            && dst_ng >= -5.3
            && (ng_margin >= 0.25 || src_ng <= -4.1 || src_min_tri <= -6.4)
        {
            return Some(DecisionReason::DictionaryMatch);
        }
        if dw >= 50
            && dst_ng >= -5.4
            && (ng_margin >= 0.70 || src_ng <= -4.35 || src_min_tri <= -6.8)
        {
            return Some(DecisionReason::DictionaryMatch);
        }
        return None;
    }

    // Case 2: Rare-collision override (both in dictionary, e.g., obscure subtitle token vs top-200 target word).
    if let (Some(dw), Some(sw)) = (dst_dict, src_dict) {
        if sw <= 240 && dw >= 800 && ng_margin >= 1.65 && dst_ng >= -4.2 {
            return Some(DecisionReason::RareCollisionOverride);
        }
        return None;
    }

    // Case 3: Out-of-vocabulary word (inflected Russian/English, rare slang, compound word, len >= 5).
    // Very strict precision gate so passwords (`kjfhsd` <-> `лоапыв`) and translit (`privet` <-> `зкшмуе`) NEVER trigger.
    if char_len >= 5
        && src_dict.is_none()
        && dst_dict.is_none()
        && dst_ng >= -4.15
        && dst_min_tri >= -6.6
        && (!src_is_pure || (src_ng <= -5.2 && ng_margin >= 2.0))
    {
        return Some(DecisionReason::NgramHighConfidence);
    }

    None
}

fn classify_hyphenated(
    src_lower: &str,
    dst_lower: &str,
    src_layout: Layout,
    dst_layout: Layout,
    models: &LanguageModels,
) -> Option<DecisionReason> {
    let src_parts: Vec<&str> = src_lower.split('-').collect();
    let dst_parts: Vec<&str> = dst_lower.split('-').collect();
    if src_parts.len() != dst_parts.len() || src_parts.len() > 3 {
        return None;
    }
    let mut dst_hits = 0usize;
    for (&sp, &dp) in src_parts.iter().zip(dst_parts.iter()) {
        if sp.is_empty() || dp.is_empty() || !is_pure_letters(dp, dst_layout) {
            return None;
        }
        if src_layout == Layout::En && models.is_cli_tech_keep(sp) {
            return None;
        }
        if is_pure_letters(sp, src_layout)
            && dict_weight(sp, src_layout, models).unwrap_or(0) >= 200
        {
            return None;
        }
        if dict_weight(dp, dst_layout, models).unwrap_or(0) >= 400 {
            dst_hits += 1;
        }
    }
    if dst_hits == dst_parts.len() {
        Some(DecisionReason::HyphenatedMatch)
    } else {
        None
    }
}

/// Apply Double-Caps (`ПРивет` -> `Привет`) or Inverted CapsLock (`пРИВЕТ` -> `Привет`) fixes
/// after deciding to switch layout, returning `(updated_strokes, toggle_capslock)`.
#[allow(clippy::too_many_arguments)]
fn apply_case_fixes_to_strokes(
    strokes: &[KeyStroke],
    lead: usize,
    end: usize,
    target_layout: Layout,
    ru_variant: RuVariant,
    capslock_at_trigger: bool,
    config: &RaskladConfig,
    models: &LanguageModels,
) -> (Vec<KeyStroke>, bool) {
    if let Some((fixed, toggle_caps, _)) = try_in_place_case_fix(
        strokes,
        lead,
        end,
        target_layout,
        ru_variant,
        capslock_at_trigger,
        config,
        models,
    ) {
        (fixed, toggle_caps)
    } else {
        (strokes.to_vec(), false)
    }
}

#[allow(clippy::too_many_arguments)]
fn try_in_place_case_fix(
    strokes: &[KeyStroke],
    lead: usize,
    end: usize,
    layout: Layout,
    ru_variant: RuVariant,
    capslock_at_trigger: bool,
    config: &RaskladConfig,
    models: &LanguageModels,
) -> Option<(Vec<KeyStroke>, bool, DecisionReason)> {
    let core = &strokes[lead..end];
    let text = decode_strokes_with_variant(core, layout, ru_variant);
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 3 || !chars.iter().all(|&c| is_letter_for(c, layout)) {
        return None;
    }
    if models.is_acronym_keep(&text) {
        return None;
    }

    let lower = text.to_lowercase();
    let dict_w = dict_weight(&lower, layout, models).unwrap_or(0);

    // 1. Inverted CapsLock: first char lowercase, ALL remaining chars uppercase (`пРИВЕТ`, `hELLO`).
    // Only toggle CapsLock off if it is STILL active at the trigger (so manually disabling CapsLock
    // before pressing Space never turns it back on!).
    if config.fix_inverted_capslock
        && chars[0].is_lowercase()
        && chars[1..].iter().all(|c| c.is_uppercase())
    {
        let caps_seen_in_word = core.iter().any(|s| s.capslock);
        if caps_seen_in_word || dict_w >= 300 {
            let toggle_caps = capslock_at_trigger;
            let mut out = strokes.to_vec();
            for (idx, s) in out[lead..end].iter_mut().enumerate() {
                *s = s.with_letter_case_with_variant(layout, idx == 0, false, ru_variant);
            }
            return Some((out, toggle_caps, DecisionReason::InvertedCapsLockFix));
        }
    }

    // 2. Accidental Double-Caps: first 2 chars uppercase, all remaining lowercase (`ПРивет`, `ТАк`, `VFibyf`->`Машина`).
    if config.fix_double_caps
        && chars[0].is_uppercase()
        && chars[1].is_uppercase()
        && chars[2..].iter().all(|c| c.is_lowercase())
    {
        let allowed_len = chars.len() >= 4 || (chars.len() == 3 && dict_w >= 700);
        if allowed_len && dict_w >= 250 {
            let mut out = strokes.to_vec();
            out[lead + 1] = out[lead + 1].with_letter_case_with_variant(
                layout,
                false,
                capslock_at_trigger,
                ru_variant,
            );
            return Some((out, false, DecisionReason::DoubleCapsFix));
        }
    }

    None
}

#[inline]
fn is_letter_for(ch: char, layout: Layout) -> bool {
    match layout {
        Layout::En => ch.is_ascii_alphabetic(),
        Layout::Ru => is_cyrillic_letter(ch),
    }
}

#[inline]
fn is_pure_letters(s: &str, layout: Layout) -> bool {
    !s.is_empty() && s.chars().all(|c| is_letter_for(c, layout))
}

#[inline]
fn dict_weight(lower: &str, layout: Layout, models: &LanguageModels) -> Option<u64> {
    match layout {
        Layout::En => models.en_word_weight(lower),
        Layout::Ru => models.ru_word_weight(lower),
    }
}

#[inline]
fn ngram_stats(lower: &str, layout: Layout, models: &LanguageModels) -> (f32, f32) {
    match layout {
        Layout::En => models.en_ngram_stats(lower),
        Layout::Ru => models.ru_ngram_stats(lower),
    }
}
