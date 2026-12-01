use rasklad_core::{
    classify, encode_text_as_strokes, AppProfile, Decision, Engine, EngineAction, FieldState,
    KeyStroke, Layout, ModifierState, PhysicalKey, RaskladConfig,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

fn eval(word: &str, layout: Layout, cfg: &RaskladConfig) -> Decision {
    let strokes = encode_text_as_strokes(word, layout);
    let empty = HashSet::new();
    classify(&strokes, layout, false, cfg, &empty, &empty)
}

#[test]
fn canonical_en_to_ru_and_ru_to_en() {
    let cfg = RaskladConfig::default();

    let en_to_ru = [
        ("ghbdtn", "привет"),
        ("Ghbdtn", "Привет"),
        ("rfr", "как"),
        ("ltkf&", "дела?"),
        ("k.,k.", "люблю"),
        (";bpym", "жизнь"),
        ("[jhjij", "хорошо"),
        ("`krf", "ёлка"),
        ("c]tcnm", "съесть"),
        ("ghbdtn/", "привет."),
        ("ghbdtn!", "привет!"),
        ("'nj", "это"),
        ("xnj", "что"),
        ("nen", "тут"),
        ("ult", "где"),
        ("xf.", "чаю"),
        ("xnj-nj", "что-то"),
        ("VFibyf", "Машина"),
        ("plhfdcndeqnt", "здравствуйте"),
        ("cgfcb,j", "спасибо"),
        ("ghjuhfvvbhjdfybt", "программирование"),
        ("hfcrkflrf", "раскладка"),
    ];
    for (input, expected) in en_to_ru {
        match eval(input, Layout::En, &cfg) {
            Decision::SwitchLayout {
                target_layout,
                replacement_text,
                ..
            } => {
                assert_eq!(target_layout, Layout::Ru, "input={input}");
                assert_eq!(replacement_text, expected, "input={input}");
            }
            other => panic!("expected SwitchLayout({expected}) for `{input}`, got {other:?}"),
        }
    }

    let ru_to_en = [
        ("руддщ", "hello"),
        ("Руддщ", "Hello"),
        ("цщкдв", "world"),
        ("знерщт", "python"),
        ("кгые", "rust"),
        ("дштгч", "linux"),
        ("пше", "git"),
        ("вщтэе", "don't"),
        ("сщьзгеук", "computer"),
        ("лунищфкв", "keyboard"),
        ("цштвщцы", "windows"),
    ];
    for (input, expected) in ru_to_en {
        match eval(input, Layout::Ru, &cfg) {
            Decision::SwitchLayout {
                target_layout,
                replacement_text,
                ..
            } => {
                assert_eq!(target_layout, Layout::En, "input={input}");
                assert_eq!(replacement_text, expected, "input={input}");
            }
            other => panic!("expected SwitchLayout({expected}) for `{input}`, got {other:?}"),
        }
    }
}

#[test]
fn opt_in_two_letter_words() {
    let default_cfg = RaskladConfig::default();
    for w in ["yt", "lf", "yf", "jy", "in", "he", "ok", "to", "no"] {
        assert_eq!(
            eval(w, Layout::En, &default_cfg),
            Decision::Keep,
            "2-letter `{w}` must be Keep by default"
        );
    }

    let optin_cfg = RaskladConfig {
        convert_safe_two_letter: true,
        ..Default::default()
    };
    for (en, ru) in [("yt", "не"), ("lf", "да"), ("yf", "на"), ("jy", "он")] {
        match eval(en, Layout::En, &optin_cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::Ru,
                replacement_text,
                ..
            } => assert_eq!(replacement_text, ru),
            other => panic!("opt-in `{en}` expected {ru}, got {other:?}"),
        }
    }
    for safe_en in [
        "in", "he", "ok", "to", "no", "we", "me", "my", "by", "vs", "do", "go",
    ] {
        assert_eq!(
            eval(safe_en, Layout::En, &optin_cfg),
            Decision::Keep,
            "colliding `{safe_en}` must stay Keep even with opt-in"
        );
    }
}

#[test]
fn double_caps_and_inverted_capslock_with_acronym_protection() {
    let cfg = RaskladConfig::default();

    match eval("ПРивет", Layout::Ru, &cfg) {
        Decision::FixCase {
            replacement_text,
            toggle_capslock: false,
            ..
        } => assert_eq!(replacement_text, "Привет"),
        other => panic!("expected FixCase(Привет), got {other:?}"),
    }
    match eval("HEllo", Layout::En, &cfg) {
        Decision::FixCase {
            replacement_text,
            toggle_capslock: false,
            ..
        } => assert_eq!(replacement_text, "Hello"),
        other => panic!("expected FixCase(Hello), got {other:?}"),
    }

    // Inverted CapsLock while CapsLock is STILL active at trigger -> toggle_capslock == true.
    let strokes: Vec<KeyStroke> = vec![
        KeyStroke::new(PhysicalKey::G, true, true),
        KeyStroke::new(PhysicalKey::H, false, true),
        KeyStroke::new(PhysicalKey::B, false, true),
        KeyStroke::new(PhysicalKey::D, false, true),
        KeyStroke::new(PhysicalKey::T, false, true),
        KeyStroke::new(PhysicalKey::N, false, true),
    ];
    let empty = HashSet::new();
    match classify(&strokes, Layout::Ru, true, &cfg, &empty, &empty) {
        Decision::FixCase {
            replacement_text,
            toggle_capslock: true,
            ..
        } => assert_eq!(replacement_text, "Привет"),
        other => panic!("expected InvertedCapsLockFix(Привет, toggle=true), got {other:?}"),
    }

    // Regression: user manually turned CapsLock OFF before pressing Space -> toggle_capslock MUST be false!
    match classify(&strokes, Layout::Ru, false, &cfg, &empty, &empty) {
        Decision::FixCase {
            replacement_text,
            toggle_capslock: false,
            ..
        } => assert_eq!(replacement_text, "Привет"),
        other => panic!("expected InvertedCapsLockFix(Привет, toggle=false), got {other:?}"),
    }

    for protected in [
        "PCs", "VMware", "HTTP", "API", "JSON", "SQL", "iOS", "macOS", "WiFi", "МВт", "ГГц", "МБ",
    ] {
        let layout = if protected.is_ascii() {
            Layout::En
        } else {
            Layout::Ru
        };
        assert_eq!(
            eval(protected, layout, &cfg),
            Decision::Keep,
            "acronym `{protected}` must stay Keep"
        );
    }
}

#[test]
fn zero_broken_cli_urls_paths_punctuation_passwords_slang_and_translit() {
    let cfg = RaskladConfig::default();

    let en_protected = [
        // English words with trailing/surrounding punctuation (regression for `it.` -> `шею`, `bye.` -> `иную`)
        "it.",
        "bye.",
        "ok.",
        "ok,",
        "yes.",
        "yes,",
        "no.",
        "no,",
        "hi.",
        "to.",
        "in.",
        "he.",
        "me.",
        "by.",
        "so.",
        "do.",
        "go.",
        "we.",
        "my.",
        "up.",
        "on.",
        "at.",
        "or.",
        "is.",
        "be.",
        "the.",
        "and,",
        "for.",
        "you.",
        "hello.",
        "world,",
        "rust.",
        "linux.",
        "git.",
        "ssh,",
        "'hello'",
        "[test]",
        "don't.",
        "it's,",
        // CLI & dev
        "git",
        "ssh",
        "sudo",
        "npm",
        "npx",
        "cargo",
        "rustup",
        "vim",
        "nvim",
        "cat",
        "ls",
        "cd",
        "rg",
        "fd",
        "apt",
        "yay",
        "pacman",
        "docker",
        "kubectl",
        "tmux",
        "awk",
        "sed",
        "grep",
        "chmod",
        "chown",
        "curl",
        "wget",
        "htop",
        "systemd",
        "evdev",
        "uinput",
        "wayland",
        "x11",
        "hyprctl",
        "swaymsg",
        "waybar",
        "the",
        "and",
        "for",
        "you",
        "are",
        "not",
        "can",
        "all",
        // URLs / paths / dotfiles / code
        "https://github.com/kissabmi/rasklad",
        "http://localhost:8080",
        "www.example.com",
        "user@example.com",
        "/etc/udev/rules.d",
        "~/.config/rasklad/config.toml",
        "main.rs",
        "Cargo.toml",
        ".env",
        ".gitignore",
        "foo_bar",
        "snake_case_name",
        "camelCaseVar",
        "getUserId",
        "pull-request",
        "my-app",
        "--release",
        "v0.1.0",
        "sha256",
        // Contractions
        "don't",
        "can't",
        "won't",
        "it's",
        "i'm",
        "you're",
        "didn't",
        "wouldn't",
        // Passwords / random gibberish
        "kjfhsd",
        "qwerty123",
        "x8kLp9m",
        "zxcvbnm",
        "p@ssw0rd!",
        "aB3$dE9!kL",
        // Intentional Russian translit
        "privet",
        "poka",
        "spasibo",
        "horosho",
        "kak",
        "dela",
        "rabota",
        "norm",
        "vse",
        "krch",
    ];
    for tok in en_protected {
        assert_eq!(
            eval(tok, Layout::En, &cfg),
            Decision::Keep,
            "EN protected token `{tok}` was falsely modified!"
        );
    }

    let ru_protected = [
        "беру",
        "берут",
        "быть",
        "бред",
        "блок",
        "юмор",
        "жизнь",
        "хорошо",
        "ёлка",
        "съесть",
        "крч",
        "чето",
        "типо",
        "спс",
        "пж",
        "лол",
        "кек",
        "норм",
        "имба",
        "хз",
        "ща",
        "щас",
        "ток",
        "ваще",
        "мб",
        "прив",
        "бро",
        "лан",
        "чел",
        "фигня",
        "гит",
        "докер",
        "линукс",
        "винда",
        "телега",
        "дискорд",
        "коммит",
        "пуш",
        "деплой",
        "баг",
        "фича",
        "нейронка",
        "привет",
        "как",
        "дела",
        "люблю",
        "раскладка",
        "штучка",
        "программа",
        "работает",
        "быстро",
        "клавиатура",
        "пароль",
    ];
    for tok in ru_protected {
        assert_eq!(
            eval(tok, Layout::Ru, &cfg),
            Decision::Keep,
            "RU protected token `{tok}` was falsely modified!"
        );
    }
}

#[test]
fn engine_regressions_and_state_machine() {
    let cfg = RaskladConfig::default();

    // Regression: `mongodb-compass` must NOT match `pass`!
    assert_eq!(
        cfg.profile_for_app(Some("mongodb-compass")),
        AppProfile::General
    );
    assert_eq!(cfg.profile_for_app(Some("pass")), AppProfile::Disabled);
    assert_eq!(
        cfg.profile_for_app(Some("org.keepassxc.KeePassXC")),
        AppProfile::Disabled
    );

    let mut engine = Engine::new(cfg, Layout::En, true);
    // Regression: Engine starts in FieldState::Unknown before first focus signal.
    assert_eq!(engine.field_state(), FieldState::Unknown);

    let now = Instant::now();
    let mods = ModifierState::default();

    // 1. ChatBrowser: Enter converts BEFORE send and invalidates Undo; Shift+Enter passes through!
    engine.set_focus(Some("org.telegram.desktop"), FieldState::EditableNormal);
    assert_eq!(engine.profile(), AppProfile::ChatBrowser);
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        assert_eq!(engine.on_key_down(s.key, mods, now), EngineAction::Pass);
    }
    let shift_mods = ModifierState {
        shift: true,
        ..Default::default()
    };
    assert_eq!(
        engine.on_key_down(PhysicalKey::Enter, shift_mods, now),
        EngineAction::Pass,
        "Shift+Enter must never be hijacked into plain Enter!"
    );

    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        assert_eq!(engine.on_key_down(s.key, mods, now), EngineAction::Pass);
    }
    match engine.on_key_down(PhysicalKey::Enter, mods, now) {
        EngineAction::Replace(plan) => {
            assert_eq!(plan.replacement_text, "привет");
            assert_eq!(plan.trigger, Some(PhysicalKey::Enter));
        }
        other => panic!("expected Enter Replace, got {other:?}"),
    }
    assert_eq!(
        engine.on_key_down(PhysicalKey::Backspace, mods, now),
        EngineAction::Pass
    );

    // 2. Regression: `ghbdtn -> Space -> Space -> Backspace` MUST NOT Undo!
    engine.set_layout(Layout::En, false);
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        engine.on_key_down(s.key, mods, now);
    }
    assert!(matches!(
        engine.on_key_down(PhysicalKey::Space, mods, now),
        EngineAction::Replace(_)
    ));
    assert_eq!(
        engine.on_key_down(PhysicalKey::Space, mods, now),
        EngineAction::Pass
    );
    assert_eq!(
        engine.on_key_down(PhysicalKey::Backspace, mods, now),
        EngineAction::Pass,
        "second Space must invalidate Undo!"
    );

    // 3. Regression: >48-char token overflow must stay suppressed until delimiter (never convert tail!).
    engine.set_layout(Layout::En, false);
    let long_prefix = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"; // 50 chars
    for s in encode_text_as_strokes(long_prefix, Layout::En) {
        engine.on_key_down(s.key, mods, now);
    }
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        engine.on_key_down(s.key, mods, now);
    }
    assert_eq!(
        engine.on_key_down(PhysicalKey::Space, mods, now),
        EngineAction::Pass,
        "tail after >48-char token overflow must NOT be converted!"
    );

    // 4. Regression: `strict_password_guard=true` + `Password -> click -> Pause` MUST NOT trigger ConvertSelection!
    let strict_cfg = RaskladConfig {
        strict_password_guard: true,
        ..Default::default()
    };
    let mut strict_engine = Engine::new(strict_cfg, Layout::En, true);
    assert_eq!(
        strict_engine.on_key_down(PhysicalKey::Pause, mods, now),
        EngineAction::Pass,
        "initial Unknown field under strict guard must block ConvertSelection"
    );
    strict_engine.set_focus(Some("firefox"), FieldState::Password);
    strict_engine.on_pointer_or_external_reset();
    assert_eq!(strict_engine.field_state(), FieldState::Unknown);
    assert_eq!(
        strict_engine.on_key_down(PhysicalKey::Pause, mods, now),
        EngineAction::Pass,
        "click after Password field under strict guard must block ConvertSelection"
    );

    // 5. Regression: `Shift -> letter -> Shift` within 350ms MUST NOT fire Double-Shift!
    let ds_cfg = RaskladConfig {
        manual_hotkey: "double_shift".into(),
        ..Default::default()
    };
    let mut ds_engine = Engine::new(ds_cfg, Layout::En, true);
    ds_engine.set_focus(Some("kitty"), FieldState::EditableNormal);
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        ds_engine.on_key_down(s.key, mods, now);
    }
    let t1 = now + Duration::from_millis(50);
    let t2 = now + Duration::from_millis(120);
    let t3 = now + Duration::from_millis(200);
    assert_eq!(
        ds_engine.on_key_down(PhysicalKey::LeftShift, mods, t1),
        EngineAction::Pass
    );
    assert_eq!(
        ds_engine.on_key_up(PhysicalKey::LeftShift, t1),
        EngineAction::Pass
    );
    assert_eq!(
        ds_engine.on_key_down(PhysicalKey::A, mods, t2),
        EngineAction::Pass
    );
    assert_eq!(
        ds_engine.on_key_down(PhysicalKey::LeftShift, mods, t3),
        EngineAction::Pass
    );
    assert_eq!(
        ds_engine.on_key_up(PhysicalKey::LeftShift, t3),
        EngineAction::Pass,
        "Shift -> letter -> Shift must NOT trigger double_shift!"
    );

    // Real consecutive Double-Shift still works!
    let t4 = now + Duration::from_millis(320);
    assert_eq!(
        ds_engine.on_key_down(PhysicalKey::LeftShift, mods, t4),
        EngineAction::Pass
    );
    assert!(matches!(
        ds_engine.on_key_up(PhysicalKey::LeftShift, t4),
        EngineAction::Replace(_)
    ));

    // 6. Cross-session Undo persistence works via `seed_prior_undo_words` when opt-in `auto_learn_on_undo = true`!
    let learn_cfg = RaskladConfig {
        auto_learn_on_undo: true,
        ..Default::default()
    };
    let mut e1 = Engine::new(learn_cfg.clone(), Layout::En, true);
    e1.set_focus(Some("firefox"), FieldState::EditableNormal);
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        e1.on_key_down(s.key, mods, now);
    }
    assert!(matches!(
        e1.on_key_down(PhysicalKey::Space, mods, now),
        EngineAction::Replace(_)
    ));
    match e1.on_key_down(PhysicalKey::Backspace, mods, now) {
        EngineAction::Undo(plan) => assert!(plan.persist_ignore_word.is_none()),
        other => panic!("expected first Undo, got {other:?}"),
    }
    let carried = e1.undo_once_words();
    assert_eq!(carried, vec!["ghbdtn".to_string()]);

    let mut e2 = Engine::new(learn_cfg, Layout::En, true);
    e2.seed_prior_undo_words(carried);
    e2.set_focus(Some("firefox"), FieldState::EditableNormal);
    for s in encode_text_as_strokes("ghbdtn", Layout::En) {
        e2.on_key_down(s.key, mods, now);
    }
    assert!(matches!(
        e2.on_key_down(PhysicalKey::Space, mods, now),
        EngineAction::Replace(_)
    ));
    match e2.on_key_down(PhysicalKey::Backspace, mods, now) {
        EngineAction::Undo(plan) => {
            assert_eq!(plan.persist_ignore_word.as_deref(), Some("ghbdtn"));
        }
        other => panic!("expected cross-session persistent Undo, got {other:?}"),
    }
}

#[test]
fn accuracy_benchmark_precision_gate() {
    let cfg = RaskladConfig::default();

    let ru_samples = [
        "привет как дела сегодня вечером пойдём гулять в парк или посмотрим фильм дома",
        "короче я вчера починил баг в проекте и залил коммит на гитхаб вроде всё работает норм",
        "слушай можешь скинуть ссылку на доку а то я забыл где лежит конфиг сервиса",
        "погода сегодня отличная солнце светит и совсем не холодно можно без куртки выйти",
        "я люблю программировать на расте потому что компилятор сразу ловит половину ошибок",
        "съешь ещё этих мягких французских булок да выпей чаю жизнь прекрасна и удивительна",
        "хорошо давай созвонимся завтра утром и обсудим план релиза и список задач",
        "ёлка стоит в углу комнаты пахнет хвоей и мандаринами скоро новый год",
        "ребята спасибо огромное за помощь без вас я бы до ночи сидел с этим драйвером",
        "чето у меня телега лагает на ноуте надо перезагрузить сессию и проверить сеть",
        "в целом идея классная только надо аккуратно проверить пароли и права доступа",
        "не забудь выключить капслок а то пишешь как будто кричишь на всех в чате",
    ];
    let en_samples = [
        "hello world. this is a quick check of normal english typing, without any false switches.",
        "please review the pull request when you have time, and leave comments on the architecture.",
        "the keyboard layout switcher runs locally with zero telemetry and low memory usage.",
        "we should verify fast typing, multi keyboard hotplug, and focus switching before release.",
        "don't forget to check the return count and handle partial events safely without retrying.",
        "modern linux desktop sessions use wayland compositors like hyprland, sway, cosmic, and kde.",
        "installing a single native binary should be fast, simple, and cleanly reversible.",
        "russian and english users often switch layouts dozens of times every single hour.",
        "our precision first detector keeps technical commands, urls, file paths, and acronyms intact.",
        "sometimes people accidentally type a word with two leading capitals or inverted capslock.",
        "it. bye. ok, yes. no, hi. we. me. to. in. he. by. so. do. go. all good.",
    ];
    let tech_samples = [
        "git status cargo test clippy fmt release workspace target linux windows",
        "sudo systemctl enable now rasklad helper service udev rules input uinput",
        "curl ssh rsync grep awk sed chmod chown mkdir ls cd cat pwd ps kill",
        "json toml yaml html css wasm sql http https localhost api url cpu gpu ram",
        "main.rs config.toml Cargo.lock README.md .gitignore .env /etc/systemd/system",
        "foo_bar baz_qux camelCase getUserId HTTPServer VMware PCs macOS iOS WiFi",
    ];

    // Measure strictly on UNIQUE tokens (no artificial loop multiplication!).
    let mut ru_uniq = HashSet::new();
    let mut ru_fp = Vec::new();
    for line in ru_samples {
        for word in line.split_whitespace() {
            if ru_uniq.insert(word) && !matches!(eval(word, Layout::Ru, &cfg), Decision::Keep) {
                ru_fp.push(word.to_string());
            }
        }
    }

    let mut en_uniq = HashSet::new();
    let mut en_fp = Vec::new();
    for line in en_samples {
        for word in line.split_whitespace() {
            if en_uniq.insert(word) && !matches!(eval(word, Layout::En, &cfg), Decision::Keep) {
                en_fp.push(word.to_string());
            }
        }
    }

    let mut tech_uniq = HashSet::new();
    let mut tech_fp = Vec::new();
    for line in tech_samples {
        for word in line.split_whitespace() {
            if tech_uniq.insert(word) && !matches!(eval(word, Layout::En, &cfg), Decision::Keep) {
                tech_fp.push(word.to_string());
            }
        }
    }

    // Recall on mistyped words (len >= 3, clean alphabetic words).
    let mut mistyped_total = 0usize;
    let mut mistyped_caught = 0usize;
    let mut missed = Vec::new();
    for line in ru_samples {
        for word in line.split_whitespace() {
            if word.chars().count() < 3 {
                continue;
            }
            let strokes = encode_text_as_strokes(word, Layout::Ru);
            let en_garbled = rasklad_core::decode_strokes(&strokes, Layout::En);
            mistyped_total += 1;
            match eval(&en_garbled, Layout::En, &cfg) {
                Decision::SwitchLayout {
                    target_layout: Layout::Ru,
                    ..
                } => mistyped_caught += 1,
                _ => missed.push(format!("{en_garbled}->{word}")),
            }
        }
    }
    for line in en_samples {
        for raw_word in line.split_whitespace() {
            let word = raw_word.trim_matches(|c: char| matches!(c, '.' | ','));
            if word.chars().count() < 3 {
                continue;
            }
            let strokes = encode_text_as_strokes(word, Layout::En);
            let ru_garbled = rasklad_core::decode_strokes(&strokes, Layout::Ru);
            mistyped_total += 1;
            match eval(&ru_garbled, Layout::Ru, &cfg) {
                Decision::SwitchLayout {
                    target_layout: Layout::En,
                    ..
                } => mistyped_caught += 1,
                _ => missed.push(format!("{ru_garbled}->{word}")),
            }
        }
    }

    let recall = mistyped_caught as f64 / mistyped_total.max(1) as f64 * 100.0;
    println!(
        "UNIQUE SAMPLE PRECISION: RU {}/{} | EN+punct {}/{} | TECH {}/{}",
        ru_fp.len(),
        ru_uniq.len(),
        en_fp.len(),
        en_uniq.len(),
        tech_fp.len(),
        tech_uniq.len()
    );
    println!(
        "RECALL (len>=3): {mistyped_caught}/{mistyped_total} ({recall:.1}%), missed: {missed:?}"
    );

    assert!(ru_fp.is_empty(), "RU FP: {ru_fp:?}");
    assert!(en_fp.is_empty(), "EN+punct FP: {en_fp:?}");
    assert!(tech_fp.is_empty(), "TECH FP: {tech_fp:?}");
    assert!(recall >= 95.0, "Recall too low: {recall:.1}%");

    // Held-out OOV precision test on real words BEYOND our FST training cutoffs (if data/raw is present):
    // RU ranks 125,000..135,000 (10,000 OOV Russian words) and EN ranks 85,000..95,000 (10,000 OOV English words)!
    let raw_ru =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/raw/ru_full.txt");
    let raw_en =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/raw/en_full.txt");
    if raw_ru.exists() && raw_en.exists() {
        let mut oov_ru = 0usize;
        let mut oov_ru_fp = Vec::new();
        for line in std::fs::read_to_string(&raw_ru)
            .unwrap()
            .lines()
            .skip(130_000)
        {
            let Some(w) = line.split_whitespace().next() else {
                continue;
            };
            if w.chars().count() < 3 || !w.chars().all(rasklad_core::keymap::is_cyrillic_letter) {
                continue;
            }
            oov_ru += 1;
            if !matches!(eval(w, Layout::Ru, &cfg), Decision::Keep) {
                oov_ru_fp.push(w.to_string());
            }
            if oov_ru >= 10_000 {
                break;
            }
        }

        let mut oov_en = 0usize;
        let mut oov_en_fp = Vec::new();
        for line in std::fs::read_to_string(&raw_en)
            .unwrap()
            .lines()
            .skip(90_000)
        {
            let Some(w) = line.split_whitespace().next() else {
                continue;
            };
            if w.chars().count() < 3 || !w.chars().all(|c| c.is_ascii_lowercase()) {
                continue;
            }
            oov_en += 1;
            if !matches!(eval(w, Layout::En, &cfg), Decision::Keep) {
                oov_en_fp.push(w.to_string());
            }
            if oov_en >= 10_000 {
                break;
            }
        }

        println!(
            "HELD-OUT OOV 10k PRECISION: RU {}/{} (ex: {:?}) | EN {}/{} (ex: {:?})",
            oov_ru_fp.len(),
            oov_ru,
            &oov_ru_fp[..oov_ru_fp.len().min(10)],
            oov_en_fp.len(),
            oov_en,
            &oov_en_fp[..oov_en_fp.len().min(10)],
        );
        // Note: OpenSubtitles OOV tail (>90k) includes occasional actual typos/foreign words,
        // so we assert a tight upper bound here and inspect any hits.
        assert!(
            oov_ru_fp.len() <= 15,
            "RU OOV 10k FP too high ({}): {:?}",
            oov_ru_fp.len(),
            &oov_ru_fp[..oov_ru_fp.len().min(10)]
        );
        assert!(
            oov_en_fp.len() <= 15,
            "EN OOV 10k FP too high ({}): {:?}",
            oov_en_fp.len(),
            &oov_en_fp[..oov_en_fp.len().min(10)]
        );
    }
}
