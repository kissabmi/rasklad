use crate::config::RaskladConfig;
use crate::keymap::{
    decode_strokes_with_variant, is_cyrillic_letter, KeyStroke, Layout, PhysicalKey, RuVariant,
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

    // 1. Check hard structural safety guards on the full token first (digits, URLs, paths, code symbols).
    if has_hard_code_or_url_markers(&source_raw, &target_raw, current_layout, ru_variant, models) {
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
            // Re-run code/dot/list/escape guards on the stripped word core so wrapping a token in
            // neutral punctuation (`(git;ls)`, `buf.v!`, `buf.v/`, Apple Russian `(\ls)`) can never
            // bypass structural safety guards!
            if (lead > 0 || end < strokes.len())
                && has_hard_code_or_url_markers(
                    &src_core,
                    &dst_core,
                    current_layout,
                    ru_variant,
                    models,
                )
            {
                return Decision::Keep;
            }
            let src_core_lower = src_core.to_lowercase();
            let dst_core_lower = dst_core.to_lowercase();

            if !persistent_ignore.contains(&src_core_lower)
                && !session_ignore.contains(&src_core_lower)
            {
                if let Some(reason) = should_switch_core(
                    core_strokes,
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
    ru_variant: RuVariant,
    models: &LanguageModels,
) -> bool {
    // Digits inside a token -> code, version, password, numbers -> never auto-convert.
    if source.chars().any(|c| c.is_ascii_digit()) {
        return true;
    }

    // Strip leading/trailing neutral sentence punctuation when checking the opposite-layout core,
    // so tokens like `d]t[fk!` (`въехал!`), `d]t[fk/` (`въехал.`), or Apple Russian `to\!` (`ещё!`)
    // are evaluated on their word core while `(\ls)`, `(git;ls)`, `buf.v!` are never bypassed.
    let source_core = source.trim_matches(['!', '?', '(', ')', '"', '«', '»', '—']);
    let src_core_lower = source_core.to_lowercase();
    let target_core_lower = target
        .trim_matches(['!', '?', '.', ',', ';', ':', '(', ')', '"', '«', '»', '—'])
        .to_lowercase();
    let target_core_pure_ru = is_pure_letters(&target_core_lower, Layout::Ru);
    let target_core_ru_dict = if target_core_pure_ru {
        models.ru_word_weight(&target_core_lower)
    } else {
        None
    };

    // Backslash is a path/escape char EXCEPT on macOS Apple Russian where `\` is Cyrillic `ё`
    // (e.g. `\;br` -> `ёжик`, `to\!` -> `ещё!`, `dc\` -> `всё`). Still protect shell/LaTeX
    // escapes like `\cat`, `\ls`, `(\ls)`, `\rm`, `\begin` even when `ё->е` folding collides (`ёды`/`еды`)!
    let backslash_is_code = if source_core.contains('\\') {
        if current_layout == Layout::En
            && ru_variant == RuVariant::RussianApple
            && target_core_pure_ru
        {
            let rest_after_bs = source_core.strip_prefix('\\').map(|r| {
                r.trim_end_matches(['!', '?', ')', '"', '.', ',', ';', ':'])
                    .to_ascii_lowercase()
            });
            let escaped_strong_en = rest_after_bs.as_deref().is_some_and(|rest| {
                !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_alphabetic())
                    && (models.is_cli_tech_keep(rest)
                        || models.en_word_weight(rest).unwrap_or(0) >= 400)
            });
            let escaped_any_en = rest_after_bs.as_deref().is_some_and(|rest| {
                !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_alphabetic())
                    && models.en_word_weight(rest).unwrap_or(0) >= 200
            });
            let multi_backslash = source_core.matches('\\').count() >= 2;
            escaped_strong_en
                || ((escaped_any_en || multi_backslash) && target_core_ru_dict.is_none())
        } else {
            true
        }
    } else {
        false
    };

    // Obvious URL / email / path / shell / code symbols.
    if source.contains("://")
        || source.contains('@')
        || backslash_is_code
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

    // Matched bracket indexing like `arr[i]` or `vec[x]` in EN layout: block unless the RU
    // word core is a genuine Russian word (e.g. `двухъядерный` or `въехал!` (`d]t[fk!`)).
    if current_layout == Layout::En && source.contains('[') && source.contains(']') {
        let target_is_valid_ru = target_core_pure_ru
            && (target_core_ru_dict.is_some()
                || models.ru_ngram_stats(&target_core_lower).0 >= -3.2);
        if !target_is_valid_ru {
            return true;
        }
    }

    // Comma/semicolon-separated English/code lists (`foo,bar`, `yes,no`, `git;ls`, `df;ls;`, `(git;ls)`):
    // block unless the RU core is an actual Russian dictionary word (`ошибок`=`jib,jr`,
    // `збс`=`p,c`, `уже`=`e;t`, `даже`=`lf;t`, `кубер`=`re,th`). Never bypass via raw n-grams!
    // For shell/statement `;`, ANY CLI/strong-EN command on either side (`df;ls`, `mycmd;exit`)
    // blocks OOV conversion; for `,`, require all segments to be strong EN/CLI words (`foo,bar`).
    if current_layout == Layout::En
        && (src_core_lower.contains(',') || src_core_lower.contains(';'))
        && target_core_ru_dict.is_none()
    {
        let is_semicolon = src_core_lower.contains(';');
        let sep = if is_semicolon { ';' } else { ',' };
        let list_trimmed = src_core_lower.trim_end_matches([';', ',', '.', ':']);
        let parts: Vec<&str> = list_trimmed.split(sep).collect();
        let all_ascii_ident = parts.len() >= 2
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()));
        if all_ascii_ident {
            let is_strong_part = |p: &str| {
                p.len() >= 2
                    && (models.is_cli_tech_keep(p) || models.en_word_weight(p).unwrap_or(0) >= 500)
            };
            let all_plausible_ident = parts
                .iter()
                .all(|p| p.len() <= 2 || is_strong_part(p) || models.en_ngram_stats(p).0 >= -4.8);
            if parts.iter().all(|p| is_strong_part(p))
                || (is_semicolon && all_plausible_ident && parts.iter().any(|p| is_strong_part(p)))
            {
                return true;
            }
        }
    }

    // Dotfile / filename / domain / member-access protection (`main.rs`, `buf.v`, `buf.v!`, `buf.v.`,
    // `.env`, `google.com`, `obj.len`), while allowing Russian words containing `ю` (`.` on US QWERTY)
    // such as `люблю` (`k.,k.`), `юге` (`.ut`), `люди` (`k.lb`), `плюс` (`gk.c`), `юность` (`.yjcnm`),
    // `ключики` (`rk.xbrb`), `рюкзачок` (`h.rpfxjr`), `печенюшка` (`gtxty.irf`), `ютубчик` (`.ne,xbr`).
    if current_layout == Layout::En && src_core_lower.contains('.') {
        let dot_src = src_core_lower.trim_end_matches(['.', ',', ';', ':']);
        let (target_ru_ng, target_ru_min) = if target_core_pure_ru {
            models.ru_ngram_stats(&target_core_lower)
        } else {
            (-12.0, -15.0)
        };

        if let Some(rest) = dot_src.strip_prefix('.') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphabetic()) {
                let rest_looks_dotfile = models.is_cli_tech_keep(rest)
                    || models.en_word_weight(rest).unwrap_or(0) >= 450
                    || (target_core_ru_dict.is_none()
                        && (models.en_word_weight(rest).unwrap_or(0) >= 100
                            || models.en_ngram_stats(rest).0 >= -3.85));
                let allow_ru = target_core_pure_ru
                    && !rest_looks_dotfile
                    && (target_core_ru_dict.is_some()
                        || (target_ru_ng >= -3.35 && target_ru_min >= -6.6));
                if !allow_ru {
                    return true;
                }
            } else if !target_core_pure_ru {
                return true;
            }
        } else if dot_src.contains('.') {
            let parts: Vec<&str> = dot_src.split('.').collect();
            if parts.len() >= 2
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphabetic()))
            {
                let first = parts[0];
                let last = parts[parts.len() - 1];
                let last_is_ext = is_common_ext_or_tld(last, models);
                let first_is_strong_en = first.len() >= 2
                    && (models.is_cli_tech_keep(first)
                        || models.en_word_weight(first).unwrap_or(0) >= 400);
                let last_is_strong_en = last.len() >= 2
                    && (last_is_ext || models.en_word_weight(last).unwrap_or(0) >= 400);
                let ru_top_word = target_core_ru_dict.unwrap_or(0) >= 350;

                // Unambiguous `name.ext` / `domain.tld` / `obj.field` (`main.rs`, `buf.v`, `v.next`, `a.b`, `foo.bar`, `ya.ru`).
                // Single-letter suffix (`buf.v`, `main.c`) OR single-letter object + strong EN method (`v.next`, `s.len`)
                // is blocked whenever the RU decode is not a real dictionary word!
                let obvious_code_or_domain = (first.len() == 1 && last.len() == 1)
                    || (last.len() == 1 && target_core_ru_dict.is_none())
                    || (first.len() == 1 && last_is_strong_en && target_core_ru_dict.is_none())
                    || (!ru_top_word && last.len() >= 2 && last_is_ext)
                    || (!ru_top_word && first_is_strong_en && last_is_strong_en);

                let allow_ru = target_core_pure_ru
                    && !obvious_code_or_domain
                    && (target_core_ru_dict.unwrap_or(0) >= 50
                        || (target_ru_ng >= -3.55
                            && target_ru_min >= -7.4
                            && parts.iter().any(|p| {
                                models.en_word_weight(p).is_none()
                                    && !models.is_cli_tech_keep(p)
                                    && {
                                        let (ng, mt) = models.en_ngram_stats(p);
                                        ng <= -4.3 || mt <= -7.2
                                    }
                            })));
                if !allow_ru {
                    return true;
                }
            }
        }
    }

    // Internal camelCase protection (`getUserId`, `camelCase`, `iPhone`, `macOS`).
    // Explicitly exempt inverted CapsLock (`hELLO` / `пРИВЕТ`: lower followed by ALL upper).
    is_internal_camel_case(source)
}

fn is_common_ext_or_tld(part: &str, models: &LanguageModels) -> bool {
    if models.is_cli_tech_keep(part) {
        return true;
    }
    matches!(
        part,
        "com"
            | "org"
            | "net"
            | "ru"
            | "io"
            | "dev"
            | "app"
            | "me"
            | "ai"
            | "gg"
            | "tv"
            | "uk"
            | "de"
            | "fr"
            | "jp"
            | "cn"
            | "edu"
            | "gov"
            | "xyz"
            | "pro"
            | "site"
            | "tech"
            | "cloud"
            | "rb"
            | "pl"
            | "hs"
            | "kt"
            | "swift"
            | "dart"
            | "ini"
            | "lock"
            | "bak"
            | "old"
            | "new"
            | "dist"
            | "min"
            | "cc"
            | "cpp"
            | "hpp"
            | "cs"
            | "so"
            | "dylib"
            | "out"
            | "apk"
            | "ipa"
            | "dmg"
            | "gz"
            | "bz2"
            | "rar"
            | "img"
            | "xls"
            | "xlsx"
            | "ppt"
            | "pptx"
            | "rtf"
            | "rst"
            | "htm"
            | "sass"
            | "mjs"
            | "cjs"
            | "jsonc"
            | "service"
            | "timer"
            | "target"
            | "desktop"
            | "rules"
            | "flac"
            | "mkv"
            | "webm"
            | "avi"
            | "mov"
            | "gif"
            | "ico"
            | "bmp"
            | "ttf"
            | "otf"
            | "woff"
            | "graphql"
            | "gql"
    )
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
    core_strokes: &[KeyStroke],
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
                    && (trimmed.len() == 1
                        || models.en_word_weight(trimmed).unwrap_or(0) >= 120
                        || is_protected_elongated_en(trimmed, models))))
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

    let impossible_ru_initial = src_layout == Layout::Ru && has_impossible_ru_initial(src_lower);

    // Case 1: Target IS in dictionary, Source is NOT in dictionary.
    if let (Some(dw), None) = (dst_dict, src_dict) {
        if char_len == 3 {
            // Strict 3-letter precision gate:
            // - Unmatched punctuation in EN forming a real 3-letter RU word (`kj[`->`лох`, `yf[`->`нах`,
            //   `;er`->`жук`, `x`n`->`чёт`; EN trailing-punct words like `it.`/`ok,` were already filtered).
            if !src_is_pure && dw >= 70 && dst_ng >= -4.8 {
                return Some(DecisionReason::DictionaryMatch);
            }
            // - Impossible RU initial (`ьур`->`meh`, `ьщщ`->`moo`, `ыгы`->`sus`).
            if impossible_ru_initial && dw >= 120 && dst_ng >= -4.2 && ng_margin >= 1.50 {
                return Some(DecisionReason::DictionaryMatch);
            }
            // - Top ~350 ultra-common 3-letter words (`тут`, `где`, `как`, `что`, `the`, `and`, ...)
            //   when the source is NOT in the 80k/120k dictionary or CLI list.
            if dw >= 680 && dst_ng >= -5.5 {
                return Some(DecisionReason::DictionaryMatch);
            }
            if dw >= 580 && dst_ng >= -5.4 && (ng_margin >= 0.35 || src_ng <= -4.4) {
                return Some(DecisionReason::DictionaryMatch);
            }
            if dw >= 500 && dst_ng >= -5.0 && (ng_margin >= 0.95 || src_ng <= -4.7) {
                return Some(DecisionReason::DictionaryMatch);
            }
            // - Mid-frequency 3-letter dictionary word (`ням`, `гав`, `чет`, `неа`, `lol`, `oof`, `hug`, `nah`, `omg`)
            //   when the source 3-gram is phonotactically impossible.
            if dw >= 150 && dst_ng >= -4.2 && src_ng <= -4.75 && ng_margin >= 1.50 {
                return Some(DecisionReason::DictionaryMatch);
            }
            return None;
        }
        // Length >= 4: any real dictionary word (`dw >= 50`) converts if source is clearly wrong-layout.
        if !src_is_pure && dw >= 50 && dst_ng >= -5.6 {
            return Some(DecisionReason::DictionaryMatch);
        }
        if impossible_ru_initial && dw >= 50 && dst_ng >= -4.5 && ng_margin >= 1.0 {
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

    let is_row_mash = is_keyboard_row_mash(core_strokes);

    // Case 2b: Expressive letter elongation (`привеееет`, `круууто`, `helllllo`, `bruhhh`)
    // and exact reduplications (`гавгав`, `мяумяу`, `кваква`, `хрумхрум`, `nomnom`).
    // If `src` itself is a valid elongated word (`ещщще` -> `еще`, `helllllo` -> `hello`),
    // return `None` immediately so it NEVER falls through into OOV guessing!
    if char_len >= 4 && src_dict.is_none() && dst_dict.is_none() {
        match try_elongated_or_reduplicated_match(
            src_lower,
            dst_lower,
            src_layout,
            dst_layout,
            src_is_pure,
            src_ng,
            src_min_tri,
            ng_margin,
            is_row_mash,
            models,
        ) {
            ElongationOutcome::Match(reason) => return Some(reason),
            ElongationOutcome::KeepProtected => return None,
            ElongationOutcome::NoMatch => {}
        }
    }

    // Case 3: Out-of-vocabulary word (inflected words, diminutives, slang, neologisms, compounds).
    // Guarded against passwords, keyboard-row mashes (`fghj`, `fghjkl`, `lkjhgf`), and Russian translit (`privet`).
    if src_dict.is_none() && dst_dict.is_none() && !is_row_mash {
        // 3a. Source has raw unmatched punctuation forming pure Cyrillic letters (`,kzn`->`блят`,
        // `[etzntym`->`хуеятень`, `[etnbot`->`хуетище`, `t,kj`->`ебло`, `rk.xbrb`->`ключики`).
        if !src_is_pure
            && ((char_len == 4 && dst_ng >= -3.85 && dst_min_tri >= -7.8)
                || (char_len >= 5 && dst_ng >= -4.15 && dst_min_tri >= -8.6))
        {
            return Some(DecisionReason::NgramHighConfidence);
        }

        // 3b. Impossible Russian initial (`ь`/`ъ`/`ы+non-ы`) decoding to natural English (`smol`, `mlem`, `macbook`).
        if impossible_ru_initial
            && char_len >= 4
            && dst_ng >= -3.45
            && dst_min_tri >= -7.4
            && ng_margin >= 1.60
        {
            return Some(DecisionReason::NgramHighConfidence);
        }

        // 3c. Pure 4-letter OOV words with clear target phonology & impossible source (`чота`, `ничо`, `изич`, `rizz`).
        // Exclude 2+2 syllable repeats (`гыгы`, `хихи`, `хехе`) so laughs never flip to OOV gibberish (`usus`).
        if char_len == 4
            && !is_two_by_two_repeat(src_lower)
            && dst_ng >= -3.45
            && dst_min_tri >= -5.5
            && src_ng <= -4.95
            && src_min_tri <= -7.4
            && ng_margin >= 2.05
        {
            return Some(DecisionReason::NgramHighConfidence);
        }

        // 3d. Pure len>=5 OOV words: tiered by target phonological naturalness & impossible source trigrams.
        if char_len >= 5 {
            // Tier 1: General high-margin gate.
            if dst_ng >= -4.10 && dst_min_tri >= -6.6 && src_ng <= -5.15 && ng_margin >= 1.95 {
                return Some(DecisionReason::NgramHighConfidence);
            }
            // Tier 2: Very natural target phonology + broken source trigram & solid margin
            // (`целовашки`, `шаверма`, `видосик`, `сайтик`, `backend`, `frontend`, `refactor`, `pupper`).
            if dst_ng >= -3.15
                && dst_min_tri >= -6.2
                && src_ng <= -4.15
                && src_min_tri <= -7.2
                && ng_margin >= 1.50
            {
                return Some(DecisionReason::NgramHighConfidence);
            }
            // Tier 3: Textbook target phonology + completely impossible source trigram
            // (`агуречек`, `огуречек`, `ноутик`, `кошелечек`).
            if dst_ng >= -3.10
                && dst_min_tri >= -5.0
                && src_ng <= -4.10
                && src_min_tri <= -9.2
                && ng_margin >= 1.25
            {
                return Some(DecisionReason::NgramHighConfidence);
            }
            // Tier 4: Longer compound/loanword (len >= 7) with one rare internal seam
            // (`пофиксил`, `postgres`, `throughput`, `dockerfile`, `kubernetes`, `javascript`).
            if char_len >= 7
                && dst_ng >= -2.95
                && dst_min_tri >= -8.8
                && src_ng <= -4.35
                && src_min_tri <= -9.0
                && ng_margin >= 1.75
            {
                return Some(DecisionReason::NgramHighConfidence);
            }
            // Tier 5: Long OOV words (len >= 8) where total LLR >= 10 nats (~22,000:1 odds)
            // with textbook target phonology (`компуктер`, `задротище`, `фронтендер`).
            if char_len >= 8
                && dst_ng >= -2.95
                && dst_min_tri >= -7.0
                && src_ng <= -3.95
                && src_min_tri <= -7.0
                && ng_margin >= 1.25
            {
                return Some(DecisionReason::NgramHighConfidence);
            }
        }
    }

    None
}

/// Returns true when a 4-character string is an `ABAB` syllable repeat (`гыгы`, `хаха`, `лала`).
fn is_two_by_two_repeat(s: &str) -> bool {
    let mut it = s.chars();
    matches!(
        (it.next(), it.next(), it.next(), it.next(), it.next()),
        (Some(a), Some(b), Some(c), Some(d), None) if a == c && b == d
    )
}

/// Returns true when a Cyrillic string starts with `ь`, `ъ`, or `ы` followed by a different char
/// (which virtually never occurs in Russian, but happens constantly for EN `m...`/`s...` words).
fn has_impossible_ru_initial(src_ru_lower: &str) -> bool {
    let mut chars = src_ru_lower.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    match first {
        'ь' | 'ъ' => true,
        'ы' => chars.next().is_some_and(|second| second != 'ы'),
        _ => false,
    }
}

/// Detect horizontal keyboard-row mashes (`fghj`, `ghjjj`, `fghjkl`, `dfghjk`, `lkjhgf`, `asdfgh`,
/// `qwerty`, `zxcvbn`) so pure-OOV and elongation guessing never rewrites random key rolls.
fn is_keyboard_row_mash(strokes: &[KeyStroke]) -> bool {
    if strokes.len() < 4 {
        return false;
    }
    let key_pos = |k: PhysicalKey| -> Option<(u8, u8)> {
        Some(match k {
            PhysicalKey::Q => (0, 0),
            PhysicalKey::W => (0, 1),
            PhysicalKey::E => (0, 2),
            PhysicalKey::R => (0, 3),
            PhysicalKey::T => (0, 4),
            PhysicalKey::Y => (0, 5),
            PhysicalKey::U => (0, 6),
            PhysicalKey::I => (0, 7),
            PhysicalKey::O => (0, 8),
            PhysicalKey::P => (0, 9),
            PhysicalKey::LeftBrace => (0, 10),
            PhysicalKey::RightBrace => (0, 11),
            PhysicalKey::A => (1, 0),
            PhysicalKey::S => (1, 1),
            PhysicalKey::D => (1, 2),
            PhysicalKey::F => (1, 3),
            PhysicalKey::G => (1, 4),
            PhysicalKey::H => (1, 5),
            PhysicalKey::J => (1, 6),
            PhysicalKey::K => (1, 7),
            PhysicalKey::L => (1, 8),
            PhysicalKey::Semicolon => (1, 9),
            PhysicalKey::Apostrophe => (1, 10),
            PhysicalKey::Z => (2, 0),
            PhysicalKey::X => (2, 1),
            PhysicalKey::C => (2, 2),
            PhysicalKey::V => (2, 3),
            PhysicalKey::B => (2, 4),
            PhysicalKey::N => (2, 5),
            PhysicalKey::M => (2, 6),
            PhysicalKey::Comma => (2, 7),
            PhysicalKey::Dot => (2, 8),
            PhysicalKey::Slash => (2, 9),
            _ => return None,
        })
    };

    let mut adj = 0usize;
    let mut distinct_keys = HashSet::with_capacity(strokes.len());
    let Some(mut prev) = key_pos(strokes[0].key) else {
        return false;
    };
    distinct_keys.insert(prev);
    for s in &strokes[1..] {
        let Some(cur) = key_pos(s.key) else {
            return false;
        };
        distinct_keys.insert(cur);
        if cur.0 == prev.0 && cur.1.abs_diff(prev.1) <= 1 {
            adj += 1;
        }
        prev = cur;
    }
    // Require at least 3 distinct physical keys so legitimate elongated 2-key words (`даааа`=`lffff`)
    // aren't misclassified, while `fghj`, `ghjjj`, `fghjkl`, `lkjhgf`, `kjhjkl` all trigger.
    if distinct_keys.len() < 3 {
        return false;
    }
    let transitions = strokes.len() - 1;
    if strokes.len() == 4 {
        adj == transitions
    } else {
        adj * 5 >= transitions * 4
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElongationOutcome {
    Match(DecisionReason),
    KeepProtected,
    NoMatch,
}

fn collapse_runs(s: &str, max_run: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    let mut run = 0usize;
    for ch in s.chars() {
        if Some(ch) == prev {
            run += 1;
        } else {
            prev = Some(ch);
            run = 1;
        }
        if run <= max_run {
            out.push(ch);
        }
    }
    out
}

fn has_char_run_ge_3(s: &str) -> bool {
    let mut prev = None;
    let mut run = 0usize;
    for ch in s.chars() {
        if Some(ch) == prev {
            run += 1;
            if run >= 3 {
                return true;
            }
        } else {
            prev = Some(ch);
            run = 1;
        }
    }
    false
}

fn ends_with_double_char(s: &str) -> bool {
    let mut rev = s.chars().rev();
    matches!((rev.next(), rev.next()), (Some(a), Some(b)) if a == b)
}

/// Returns true when a punctuation-stripped ASCII lowercase word is an expressive elongation
/// of a real English word (`heyyy`, `helllllo`, `bruhhh`, `nahh`, `sooo`, `nooo`) so trailing
/// sentence punctuation (`heyyy...`, `helllllo.`, `nahh,`) never falls through to OOV guessing.
fn is_protected_elongated_en(word: &str, models: &LanguageModels) -> bool {
    if word.len() < 4 || !word.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    let run3 = has_char_run_ge_3(word);
    if !run3 && !ends_with_double_char(word) {
        return false;
    }
    let s1 = collapse_runs(word, 1);
    let s2 = collapse_runs(word, 2);
    if (s1.len() >= 3 && models.en_word_weight(&s1).unwrap_or(0) >= 120)
        || (s2.len() >= 3 && models.en_word_weight(&s2).unwrap_or(0) >= 120)
    {
        return true;
    }
    run3 && s1.len() == 2 && models.en_word_weight(&s1).unwrap_or(0) >= 400
}

#[allow(clippy::too_many_arguments)]
fn try_elongated_or_reduplicated_match(
    src_lower: &str,
    dst_lower: &str,
    src_layout: Layout,
    dst_layout: Layout,
    src_is_pure: bool,
    src_ng: f32,
    src_min_tri: f32,
    ng_margin: f32,
    is_row_mash: bool,
    models: &LanguageModels,
) -> ElongationOutcome {
    // 1. Expressive elongation (`привеееет`, `круууто`, `helllllo`, `pleeease`, `bruhhh`, `nahh`).
    let has_run_ge_3 = has_char_run_ge_3(dst_lower);
    let ends_with_double = ends_with_double_char(dst_lower);

    if has_run_ge_3 || ends_with_double {
        // Never convert an elongated word that is ALREADY a valid elongated word in `src_layout`
        // (e.g. `ещщще` -> `еще`, `helllllo` -> `hello`) — return KeepProtected so Case 3 never touches it!
        if src_is_pure {
            let s1 = collapse_runs(src_lower, 1);
            let s2 = collapse_runs(src_lower, 2);
            if (s1.chars().count() >= 3 && dict_weight(&s1, src_layout, models).is_some())
                || (s2.chars().count() >= 3 && dict_weight(&s2, src_layout, models).is_some())
            {
                return ElongationOutcome::KeepProtected;
            }
        }
        if is_row_mash {
            return ElongationOutcome::NoMatch;
        }
        for max_run in [2usize, 1usize] {
            let d_col = collapse_runs(dst_lower, max_run);
            if d_col == dst_lower || d_col.chars().count() < 3 {
                continue;
            }
            if let Some(dw) = dict_weight(&d_col, dst_layout, models) {
                let min_dw = if d_col.chars().count() == 3 { 350 } else { 200 };
                let s_col = collapse_runs(src_lower, max_run);
                let (s_col_ng, s_col_min) = if src_is_pure {
                    ngram_stats(&s_col, src_layout, models)
                } else {
                    (-10.0, -14.0)
                };
                let (d_col_ng, _) = ngram_stats(&d_col, dst_layout, models);
                let col_margin = d_col_ng - s_col_ng;
                let src_bad = !src_is_pure
                    || (src_ng <= -4.15 && (ng_margin >= 1.2 || src_min_tri <= -7.2))
                    || (s_col_ng <= -4.25 && (col_margin >= 1.4 || s_col_min <= -7.5))
                    || (has_run_ge_3 && dw >= 400 && col_margin >= 0.85 && s_col_ng <= -3.5);
                if dw >= min_dw && src_bad {
                    return ElongationOutcome::Match(DecisionReason::DictionaryMatch);
                }
            }
        }
    }

    if is_row_mash {
        return ElongationOutcome::NoMatch;
    }

    // 2. Exact reduplication (`гавгав`, `мяумяу`, `кваква`, `хрумхрум`, `нямням`, `nomnom`).
    let dst_chars: Vec<char> = dst_lower.chars().collect();
    if dst_chars.len() >= 6 && dst_chars.len() % 2 == 0 {
        let half = dst_chars.len() / 2;
        if dst_chars[..half] == dst_chars[half..] {
            let d_half: String = dst_chars[..half].iter().collect();
            let s_chars: Vec<char> = src_lower.chars().collect();
            let s_half: String = s_chars[..half.min(s_chars.len())].iter().collect();
            if src_is_pure && dict_weight(&s_half, src_layout, models).is_some() {
                return ElongationOutcome::KeepProtected;
            }
            let d_half_dict = dict_weight(&d_half, dst_layout, models).unwrap_or(0);
            let (d_half_ng, _) = ngram_stats(&d_half, dst_layout, models);
            if (d_half_dict >= 150 || (!src_is_pure && d_half_ng >= -3.6))
                && (!src_is_pure || (src_ng <= -4.4 && ng_margin >= 1.2))
            {
                return ElongationOutcome::Match(DecisionReason::NgramHighConfidence);
            }
        }
    }

    ElongationOutcome::NoMatch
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
    let mut dst_weights = Vec::with_capacity(dst_parts.len());
    let mut max_src_w = 0u64;
    for (&sp, &dp) in src_parts.iter().zip(dst_parts.iter()) {
        if sp.is_empty() || dp.is_empty() || !is_pure_letters(dp, dst_layout) {
            return None;
        }
        if src_layout == Layout::En && models.is_cli_tech_keep(sp) {
            return None;
        }
        if is_pure_letters(sp, src_layout) {
            let sw = dict_weight(sp, src_layout, models).unwrap_or(0);
            max_src_w = max_src_w.max(sw);
        }
        let dw = dict_weight(dp, dst_layout, models).unwrap_or(0);
        dst_weights.push(dw);
    }

    // Protect hyphenated source words whenever ANY source segment is a real dictionary word
    // (`my-app`, `pull-request`, `му-зы-ка`), EXCEPT ultra-high-frequency 2-part compounds like
    // `из-за` (`bp-pf`) where BOTH target parts are top-frequency (>= 750) and source is weak (< 460).
    let allow_ultra_common_pair =
        src_parts.len() == 2 && max_src_w < 460 && dst_weights.iter().all(|&dw| dw >= 750);
    if max_src_w >= 200 && !allow_ultra_common_pair {
        return None;
    }

    if dst_weights.iter().all(|&dw| dw >= 350) {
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
