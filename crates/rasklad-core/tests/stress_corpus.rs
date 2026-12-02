use rasklad_core::keymap::RuVariant;
use rasklad_core::model::LanguageModels;
use rasklad_core::{
    classify, classify_with_variant, decode_strokes, decode_strokes_with_variant,
    encode_text_as_strokes, encode_text_as_strokes_with_variant, Decision, Layout, RaskladConfig,
};
use std::collections::HashSet;

fn eval(word: &str, layout: Layout, cfg: &RaskladConfig) -> Decision {
    let strokes = encode_text_as_strokes(word, layout);
    let empty = HashSet::new();
    classify(&strokes, layout, false, cfg, &empty, &empty)
}

fn eval_variant(word: &str, layout: Layout, variant: RuVariant, cfg: &RaskladConfig) -> Decision {
    let strokes = encode_text_as_strokes_with_variant(word, layout, variant);
    let empty = HashSet::new();
    classify_with_variant(&strokes, layout, variant, false, cfg, &empty, &empty)
}

#[test]
fn diverse_ru_en_slang_diminutives_and_oov_corpus() {
    let cfg = RaskladConfig::default();

    // Owner's exact examples + fresh unseen Russian diminutives, swears, neologisms, elongations & punctuation
    let ru_must_convert = [
        // Exact user test words
        "приветик",
        "минетик",
        "пистолетик",
        "агуречек",
        "хуеблечек",
        "нямням",
        "гавгав",
        "хуй",
        "хуйня",
        "блят",
        "хуеятень",
        "хуетище",
        "всо",
        "крче",
        "наебашишь",
        "дохуя",
        "имбового",
        "приложухи",
        // Brand-new unseen crazy diminutives, compound jokes, slang derivatives (NOT in slang_ru.txt!)
        "баклажанчик",
        "картошечка",
        "пельмешечки",
        "шашлычок",
        "арбузик",
        "мандаринка",
        "чебуречек",
        "блинчики",
        "сырнички",
        "варенички",
        "котлетка",
        "сосисочка",
        "бутербродище",
        "компухтер",
        "компуктер",
        "телефонище",
        "клавиатурка",
        "мониторчик",
        "наушнички",
        "микрофончик",
        "видосичек",
        "мемасик",
        "мемасики",
        "рофлянка",
        "кринжуля",
        "кринжанул",
        "чилловый",
        "вайбик",
        "имбовейший",
        "задротище",
        "программистик",
        "кодерский",
        "багулина",
        "фичулька",
        "сервачок",
        "скриптик",
        "конфижик",
        "плагинчик",
        "терминальчик",
        "бэкендер",
        "фронтендер",
        "деплойчик",
        "коммитик",
        "репозиторчик",
        "котеночек",
        "щебеночка",
        "лисичка",
        "ежичек",
        "ёжичек",
        "бегемотик",
        "крокодильчик",
        "черепашка",
        "лягушонок",
        "единорожек",
        "дракончик",
        "дикобразик",
        "хуевина",
        "хуевинка",
        "хуевертить",
        "пиздюлина",
        "пиздюшонок",
        "ебанинка",
        "долбоебина",
        "распиздяйство",
        "залупился",
        "охренеть",
        "охрененный",
        "задолбало",
        "приколюха",
        "приколюшка",
        "вкусняшечка",
        "милашка",
        "милашность",
        "пушистик",
        "хвостатый",
        "муркотик",
        "двухъядерный",
        "сверхъестественный",
        // Expressive elongations
        "привееет",
        "привееееет",
        "круууто",
        "спасииибо",
        "даааавай",
        "плииииз",
        "хорошооо",
        "покаааа",
        // Punctuation around Russian words (including `[`+`]` and `.ut` regressions!)
        "приветик!",
        "хуйня?",
        "пистолетик.",
        "(агуречек)",
        "хуетище!",
        "въехал!",
        "юге",
        "юга",
        "юные",
        // Hyphenated Russian
        "что-нибудь",
        "кто-нибудь",
        "как-нибудь",
        "где-то",
        "куда-то",
        "почему-то",
        "всё-таки",
        "чуть-чуть",
        "из-за",
    ];

    let mut ru_missed = Vec::new();
    for word in ru_must_convert {
        // 1. Typed properly in RU -> MUST stay Keep!
        assert_eq!(
            eval(word, Layout::Ru, &cfg),
            Decision::Keep,
            "RU word `{word}` falsely modified when typed in RU!"
        );
        // 2. Mistyped in EN -> MUST convert to RU!
        let garbled = decode_strokes(&encode_text_as_strokes(word, Layout::Ru), Layout::En);
        match eval(&garbled, Layout::En, &cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::Ru,
                replacement_text,
                ..
            } if replacement_text.to_lowercase() == word.to_lowercase() => {}
            other => ru_missed.push(format!("{word} (typed `{garbled}`) -> {other:?}")),
        }
    }

    // Brand-new unseen English unusual / colloquial / diminutive / compound / tech / elongated words
    let en_must_convert = [
        // Expressive / playful / slang / weird EN (NOT in slang_en.txt!)
        "cucumber",
        "pickles",
        "pistol",
        "cupcake",
        "pancakes",
        "cheeseburger",
        "spaghetti",
        "watermelon",
        "strawberry",
        "chocolate",
        "shenanigans",
        "bamboozled",
        "flabbergasted",
        "gobsmacked",
        "hullabaloo",
        "kerfuffle",
        "malarkey",
        "nincompoop",
        "persnickety",
        "ragamuffin",
        "skedaddle",
        "thingamajig",
        "doohickey",
        "whirlwind",
        "thunderstorm",
        "butterflies",
        "skateboard",
        "headphones",
        "microphone",
        "flashlight",
        "sunglasses",
        "motherfucker",
        "bullshit",
        "dumbass",
        "jackass",
        "douchebag",
        "wholesome",
        "hilarious",
        "unbelievable",
        "extraordinary",
        "ridiculous",
        "definitely",
        "seriously",
        "obviously",
        "literally",
        "basically",
        "actually",
        "everything",
        "something",
        "whatever",
        "tomorrow",
        "yesterday",
        "snuggles",
        "cuddles",
        "kitties",
        "brownie",
        "doughnut",
        "avocado",
        "espresso",
        "cappuccino",
        "abracadabra",
        "kaboom",
        // Unseen modern tech compounds
        "overengineered",
        "microservices",
        "observability",
        "orchestrator",
        "serialization",
        "deserialization",
        "asynchronous",
        "cryptography",
        "virtualization",
        "containerized",
        "multiplayer",
        "crossplatform",
        "touchscreen",
        "trackpad",
        "keybinding",
        "compositor",
        "keystrokes",
        // Expressive elongations
        "helllllo",
        "pleeease",
        "sooooorry",
        "bruhhhh",
        "yeahhhh",
        "noooope",
        "coooool",
        // Punctuation around EN words
        "awesome!",
        "literally?",
        "fucking!",
        "(github)",
        // Modern EN slang & contractions
        "wtf",
        "lmao",
        "rofl",
        "stfu",
        "idk",
        "tbh",
        "ngl",
        "smh",
        "bruh",
        "rizz",
        "smol",
        "pupper",
        "doggo",
        "catto",
        "goated",
        "delulu",
        "skibidi",
        "don't",
        "won't",
        "can't",
        "you're",
        "doesn't",
    ];

    let mut en_missed = Vec::new();
    for word in en_must_convert {
        // 1. Typed properly in EN -> MUST stay Keep!
        assert_eq!(
            eval(word, Layout::En, &cfg),
            Decision::Keep,
            "EN word `{word}` falsely modified when typed in EN!"
        );
        // 2. Mistyped in RU -> MUST convert to EN!
        let garbled = decode_strokes(&encode_text_as_strokes(word, Layout::En), Layout::Ru);
        match eval(&garbled, Layout::Ru, &cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::En,
                replacement_text,
                ..
            } if replacement_text.to_lowercase() == word.to_lowercase() => {}
            other => en_missed.push(format!("{word} (typed `{garbled}`) -> {other:?}")),
        }
    }

    println!(
        "DIVERSE CORPUS: RU {}/{} | EN {}/{}",
        ru_must_convert.len() - ru_missed.len(),
        ru_must_convert.len(),
        en_must_convert.len() - en_missed.len(),
        en_must_convert.len()
    );
    assert!(
        ru_missed.len() <= 3,
        "Too many RU misses ({}): {ru_missed:#?}",
        ru_missed.len()
    );
    assert!(
        en_missed.len() <= 3,
        "Too many EN misses ({}): {en_missed:#?}",
        en_missed.len()
    );
}

#[test]
fn strictly_oov_generalization_runs_in_ci_without_raw_data() {
    let cfg = RaskladConfig::default();
    let models = LanguageModels::global();

    // Every word below is explicitly asserted to be ABSENT from the embedded FST dictionaries,
    // proving pure phonological / structural generalization across Linux, Windows, and macOS CI.
    let ru_oov = [
        "агуречек",
        "хуеблечек",
        "хуеятень",
        "баклажанчик",
        "пельмешечки",
        "чебуречек",
        "компуктер",
        "задротище",
        "фронтендер",
        "бэкендер",
        "клавиатурка",
        "терминальчик",
        "репозиторчик",
        "единорожек",
        "дикобразик",
        "хуевертить",
        "пиздюлина",
        "долбоебина",
        "распиздяйство",
        "приколюшка",
        "муркотик",
        "видосичек",
        "рофлянка",
        "кринжуля",
        "имбовейший",
        "программистик",
        "багулина",
        "фичулька",
        "конфижик",
        "плагинчик",
    ];
    for word in ru_oov {
        assert!(
            models.ru_word_weight(word).is_none(),
            "test bug: `{word}` must be strictly OOV (not in ru_words.fst)"
        );
        assert_eq!(eval(word, Layout::Ru, &cfg), Decision::Keep);
        let garbled = decode_strokes(&encode_text_as_strokes(word, Layout::Ru), Layout::En);
        match eval(&garbled, Layout::En, &cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::Ru,
                replacement_text,
                ..
            } => assert_eq!(replacement_text, word, "OOV RU mismatch for {word}"),
            other => panic!("Strictly-OOV RU word `{word}` (`{garbled}`) missed: {other:?}"),
        }
    }

    let en_oov = [
        "overengineered",
        "microservices",
        "observability",
        "orchestrator",
        "deserialization",
        "containerized",
        "crossplatform",
        "keybinding",
        "compositor",
        "keybindings",
        "worktrees",
        "persnickety",
        "unbothered",
        "backpressure",
        "flamegraph",
        "monorepo",
        "lockfile",
        "clickbait",
        "touchpad",
        "autocompletion",
        "deprecations",
        "memoization",
        "idempotency",
        "rehydration",
        "transpiler",
    ];
    let mut en_oov_missed = Vec::new();
    for word in en_oov {
        assert!(
            models.en_word_weight(word).is_none(),
            "test bug: `{word}` must be strictly OOV (not in en_words.fst)"
        );
        assert_eq!(eval(word, Layout::En, &cfg), Decision::Keep);
        let garbled = decode_strokes(&encode_text_as_strokes(word, Layout::En), Layout::Ru);
        match eval(&garbled, Layout::Ru, &cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::En,
                replacement_text,
                ..
            } if replacement_text == word => {}
            other => en_oov_missed.push(format!("{word} (`{garbled}`) -> {other:?}")),
        }
    }
    let en_oov_hit = en_oov.len() - en_oov_missed.len();
    println!(
        "STRICTLY-OOV CI GATE: RU {}/{} | EN {}/{}",
        ru_oov.len(),
        ru_oov.len(),
        en_oov_hit,
        en_oov.len()
    );
    assert!(
        en_oov_missed.len() <= 2,
        "Strictly-OOV EN recall too low ({en_oov_hit}/{}): {en_oov_missed:?}",
        en_oov.len()
    );
}

#[test]
fn macos_apple_russian_variant_unusual_words() {
    let cfg = RaskladConfig::default();
    for word in [
        "приветик",
        "хуеблечек",
        "хуетище",
        "ёжик",
        "ещё",
        "ещё!",
        "всё",
        "агуречек",
        "блят",
        "люблю",
        "ключики",
    ] {
        let garbled = decode_strokes_with_variant(
            &encode_text_as_strokes_with_variant(word, Layout::Ru, RuVariant::RussianApple),
            Layout::En,
            RuVariant::RussianApple,
        );
        match eval_variant(&garbled, Layout::En, RuVariant::RussianApple, &cfg) {
            Decision::SwitchLayout {
                target_layout: Layout::Ru,
                replacement_text,
                ..
            } => assert_eq!(
                replacement_text, word,
                "Apple Russian mismatch for {word} (garbled `{garbled}`)"
            ),
            other => panic!("Apple Russian missed `{word}` (garbled `{garbled}`): {other:?}"),
        }
    }

    // Shell / LaTeX backslash escapes MUST remain untouched on macOS Apple Russian!
    for escaped in [
        "\\cat",
        "\\ls",
        "(\\ls)",
        "(\\cat)",
        "\\grep",
        "\\rm",
        "\\begin",
        "\\foo\\bar",
    ] {
        assert_eq!(
            eval_variant(escaped, Layout::En, RuVariant::RussianApple, &cfg),
            Decision::Keep,
            "Apple Russian falsely modified escaped token `{escaped}`!"
        );
    }
}

#[test]
fn adversarial_zero_false_positives_translit_code_dots_and_keyrolls() {
    let cfg = RaskladConfig::default();

    let must_keep_en = [
        // Intentional Russian translit in Latin
        "privet",
        "privetik",
        "poka",
        "spasibo",
        "horosho",
        "kak",
        "dela",
        "rabota",
        "rabotaet",
        "norm",
        "vse",
        "krch",
        "koroche",
        "cheto",
        "tipo",
        "blyat",
        "blya",
        "pizdec",
        "pizdato",
        "hui",
        "huy",
        "huynya",
        "nahui",
        "pohui",
        "ebat",
        "suka",
        "mudak",
        "gandon",
        "zalupa",
        "ponyatno",
        "ponyal",
        "davai",
        "pognali",
        "seichas",
        "shas",
        "segodnya",
        "zavtra",
        "vchera",
        "kotik",
        "pesik",
        "ogurchik",
        "agurechek",
        "shaverma",
        "shavuha",
        "doshik",
        "pivasik",
        "telega",
        "kompik",
        "noutik",
        "servak",
        "prilozhuha",
        "shtuchka",
        "figovina",
        "kringe",
        "zhiza",
        "imba",
        "chelik",
        "chuvak",
        "bratan",
        "soryan",
        "pzhlst",
        "nyamnyam",
        "gavgav",
        "myau",
        "ahaha",
        "zbs",
        "sps",
        "ladno",
        "konechno",
        "voobshe",
        "vashe",
        "prosto",
        "tolko",
        "vsmysle",
        "vprincipe",
        "navernoe",
        "mozhet",
        // Horizontal keyboard-row mashes & passwords
        "fghj",
        "ghjjj",
        "asdf",
        "jkl;",
        "kjfhsd",
        "asdfgh",
        "zxcvbn",
        "qwerty",
        "lkjhgf",
        "fghjkl",
        "dfghjk",
        "ghjklm",
        "fghvbn",
        "kjhjkl",
        "rtyfgh",
        "vbnmkl",
        "hjknbm",
        "ajsdkf",
        "vbnfgh",
        "ertdfg",
        "p@ssw0rd",
        "Tr0ub4dor",
        "aBcDeF",
        // Code, lists, brackets, dotfiles, domains, filenames, member accesses
        "git;ls",
        "git;ls;",
        "(git;ls)",
        "df;ls",
        "df;ls;",
        "mycmd;exit",
        "buf.v",
        "buf.v!",
        "buf.v.",
        "buf.v/",
        "(buf.v)",
        "v.next",
        "(v.next)",
        "s.push",
        "main.c",
        "foo.h",
        "foo,bar",
        "foo,bar,",
        "(foo,bar)",
        "yes,no",
        "arr[i]",
        "vec[x]",
        "main.rs",
        "lib.rs",
        "mod.rs",
        "app.tsx",
        "index.html",
        "style.css",
        "Cargo.toml",
        "package.json",
        "README.md",
        "CHANGELOG.md",
        ".env",
        ".gitignore",
        ".bashrc",
        ".zshrc",
        ".vimrc",
        ".ssh",
        ".config",
        ".local",
        ".cache",
        "google.com",
        "github.com",
        "ya.ru",
        "vk.com",
        "t.me",
        "a.b",
        "x.y",
        "foo.bar",
        "obj.len",
        "self.ctx",
        "os.path",
        "sys.exit",
        "time.sleep",
        "json.loads",
        "re.match",
        "io.Result",
        "fs.read",
        "rasklad.rb",
        "rasklad.service",
        "helper.sock",
        "config.toml",
        "ngrams.bin",
        "ru_words.fst",
        "en_words.fst",
        "v0.3.0",
        "x86_64",
        // Elongated English words typed properly in EN (bare and with trailing sentence punctuation!)
        "helllllo",
        "pleeease",
        "coooool",
        "bruhhhh",
        "yeahhhh",
        "heyyy...",
        "heyyy.",
        "helllllo...",
        "yessss.",
        "bruhhh,",
        "nahh.",
        "sooo...",
        "nooo...",
        "'heyyy...'",
    ];

    for tok in must_keep_en {
        assert_eq!(
            eval(tok, Layout::En, &cfg),
            Decision::Keep,
            "Adversarial EN token `{tok}` falsely modified!"
        );
    }

    let must_keep_ru = [
        "ещщще",
        "му-зы-ка",
        "привееет",
        "круууто",
        "спасииибо",
        "гыгы",
        "хихи",
        "хехе",
        "хаха",
        "ахаха",
        "няшка",
        "гавгав",
        "нямням",
        "хуеблечек",
        "агуречек",
        "хуеятень",
        "хуетище",
        "блят",
        "всо",
        "крче",
        "приложухи",
        "имбового",
        "наебашишь",
        "дохуя",
        "двухъядерный",
        "сверхъестественный",
    ];

    for tok in must_keep_ru {
        assert_eq!(
            eval(tok, Layout::Ru, &cfg),
            Decision::Keep,
            "Adversarial RU token `{tok}` falsely modified!"
        );
    }
}

#[test]
fn held_out_oov_recall_and_precision_gate() {
    let cfg = RaskladConfig::default();
    let raw_ru =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/raw/ru_full.txt");
    let raw_en =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/raw/en_full.txt");
    if !raw_ru.exists() || !raw_en.exists() {
        return;
    }

    let models = LanguageModels::global();

    let mut oov_ru_tot = 0usize;
    let mut oov_ru_hit = 0usize;
    let mut oov_ru_fp = 0usize;
    for line in std::fs::read_to_string(&raw_ru)
        .unwrap()
        .lines()
        .skip(130_000)
    {
        let Some(w) = line.split_whitespace().next() else {
            continue;
        };
        if w.chars().count() < 4
            || !w.chars().all(rasklad_core::keymap::is_cyrillic_letter)
            || models.ru_word_weight(w).is_some()
        {
            continue;
        }
        oov_ru_tot += 1;
        if !matches!(eval(w, Layout::Ru, &cfg), Decision::Keep) {
            oov_ru_fp += 1;
        }
        let garbled = decode_strokes(&encode_text_as_strokes(w, Layout::Ru), Layout::En);
        if matches!(
            eval(&garbled, Layout::En, &cfg),
            Decision::SwitchLayout {
                target_layout: Layout::Ru,
                ..
            }
        ) {
            oov_ru_hit += 1;
        }
        if oov_ru_tot >= 5_000 {
            break;
        }
    }

    let mut oov_en_tot = 0usize;
    let mut oov_en_hit = 0usize;
    let mut oov_en_fp = 0usize;
    for line in std::fs::read_to_string(&raw_en)
        .unwrap()
        .lines()
        .skip(90_000)
    {
        let Some(w) = line.split_whitespace().next() else {
            continue;
        };
        if w.chars().count() < 4
            || !w.chars().all(|c| c.is_ascii_lowercase())
            || models.en_word_weight(w).is_some()
        {
            continue;
        }
        oov_en_tot += 1;
        if !matches!(eval(w, Layout::En, &cfg), Decision::Keep) {
            oov_en_fp += 1;
        }
        let garbled = decode_strokes(&encode_text_as_strokes(w, Layout::En), Layout::Ru);
        if matches!(
            eval(&garbled, Layout::Ru, &cfg),
            Decision::SwitchLayout {
                target_layout: Layout::En,
                ..
            }
        ) {
            oov_en_hit += 1;
        }
        if oov_en_tot >= 5_000 {
            break;
        }
    }

    let ru_rec = oov_ru_hit as f64 * 100.0 / oov_ru_tot as f64;
    let en_rec = oov_en_hit as f64 * 100.0 / oov_en_tot as f64;
    println!(
        "HELD-OUT OOV 5k (len>=4): RU recall={ru_rec:.1}% FP={oov_ru_fp}/{oov_ru_tot} | EN recall={en_rec:.1}% FP={oov_en_fp}/{oov_en_tot}"
    );
    assert!(ru_rec >= 89.0, "RU OOV recall too low: {ru_rec:.1}%");
    assert!(en_rec >= 82.0, "EN OOV recall too low: {en_rec:.1}%");
    assert!(oov_ru_fp <= 8, "RU OOV FP too high: {oov_ru_fp}");
    assert!(oov_en_fp <= 8, "EN OOV FP too high: {oov_en_fp}");
}
