use fst::Map;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const RU_FST_BYTES: &[u8] = include_bytes!("../data/ru_words.fst");
const EN_FST_BYTES: &[u8] = include_bytes!("../data/en_words.fst");
const NGRAMS_BYTES: &[u8] = include_bytes!("../data/ngrams.bin");

const CLI_TECH_RAW: &str = include_str!("../../../data/curated/cli_tech_keep.txt");
const ACRONYMS_RAW: &str = include_str!("../../../data/curated/acronyms_keep.txt");
const SAFE_TWO_RAW: &str = include_str!("../../../data/curated/safe_two_letter_optin.txt");

const EN_ALPHA: usize = 27;
const RU_ALPHA: usize = 33;
const MAGIC: &[u8; 8] = b"RKLNG001";

pub struct LanguageModels {
    ru_words: Map<&'static [u8]>,
    en_words: Map<&'static [u8]>,
    en_bi: Vec<i16>,
    en_tri: Vec<i16>,
    ru_bi: Vec<i16>,
    ru_tri: Vec<i16>,
    cli_tech_keep: HashSet<&'static str>,
    acronyms_keep: HashSet<&'static str>,
    safe_two_letter: HashMap<&'static str, &'static str>,
}

static MODELS: OnceLock<LanguageModels> = OnceLock::new();

impl LanguageModels {
    pub fn global() -> &'static Self {
        MODELS.get_or_init(Self::load)
    }

    fn load() -> Self {
        let ru_words = Map::new(RU_FST_BYTES).expect("embedded ru_words.fst is corrupted");
        let en_words = Map::new(EN_FST_BYTES).expect("embedded en_words.fst is corrupted");

        assert!(
            NGRAMS_BYTES.len() >= 16 && &NGRAMS_BYTES[0..8] == MAGIC,
            "embedded ngrams.bin has invalid header"
        );
        assert_eq!(NGRAMS_BYTES[8] as usize, EN_ALPHA);
        assert_eq!(NGRAMS_BYTES[9] as usize, RU_ALPHA);

        let mut offset = 16usize;
        let mut read_table = |count: usize| -> Vec<i16> {
            let end = offset + count * 2;
            assert!(end <= NGRAMS_BYTES.len(), "ngrams.bin truncated");
            let mut v = Vec::with_capacity(count);
            for chunk in NGRAMS_BYTES[offset..end].chunks_exact(2) {
                v.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            offset = end;
            v
        };

        let en_bi = read_table(EN_ALPHA * EN_ALPHA);
        let en_tri = read_table(EN_ALPHA * EN_ALPHA * EN_ALPHA);
        let ru_bi = read_table(RU_ALPHA * RU_ALPHA);
        let ru_tri = read_table(RU_ALPHA * RU_ALPHA * RU_ALPHA);

        let cli_tech_keep = CLI_TECH_RAW
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();

        let acronyms_keep = ACRONYMS_RAW
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();

        let mut safe_two_letter = HashMap::new();
        for line in SAFE_TWO_RAW.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                safe_two_letter.insert(k, v);
            }
        }

        Self {
            ru_words,
            en_words,
            en_bi,
            en_tri,
            ru_bi,
            ru_tri,
            cli_tech_keep,
            acronyms_keep,
            safe_two_letter,
        }
    }

    pub fn en_word_weight(&self, lower_ascii: &str) -> Option<u64> {
        self.en_words.get(lower_ascii.as_bytes())
    }

    pub fn ru_word_weight(&self, word: &str) -> Option<u64> {
        let folded: String = word
            .to_lowercase()
            .chars()
            .map(|c| if c == 'ё' { 'е' } else { c })
            .collect();
        self.ru_words.get(folded.as_bytes())
    }

    pub fn is_cli_tech_keep(&self, lower: &str) -> bool {
        self.cli_tech_keep.contains(lower)
    }

    pub fn is_acronym_keep(&self, exact: &str) -> bool {
        self.acronyms_keep.contains(exact)
    }

    pub fn safe_two_letter_ru(&self, en_lower: &str) -> Option<&'static str> {
        self.safe_two_letter.get(en_lower).copied()
    }

    /// Returns `(mean_logp, min_trigram_logp)` in nats (higher = more natural English).
    pub fn en_ngram_stats(&self, word_lower: &str) -> (f32, f32) {
        score_ngrams(word_lower, EN_ALPHA, &self.en_bi, &self.en_tri, en_char_idx)
    }

    /// Returns `(mean_logp, min_trigram_logp)` in nats (higher = more natural Russian).
    pub fn ru_ngram_stats(&self, word_lower: &str) -> (f32, f32) {
        score_ngrams(word_lower, RU_ALPHA, &self.ru_bi, &self.ru_tri, ru_char_idx)
    }
}

#[inline]
fn en_char_idx(ch: char) -> Option<usize> {
    if ch.is_ascii_lowercase() {
        Some((ch as u8 - b'a') as usize + 1)
    } else {
        None
    }
}

#[inline]
fn ru_char_idx(ch: char) -> Option<usize> {
    let ch = if ch == 'ё' { 'е' } else { ch };
    let code = ch as u32;
    let a = 'а' as u32;
    let ya = 'я' as u32;
    if (a..=ya).contains(&code) {
        Some((code - a) as usize + 1)
    } else {
        None
    }
}

fn score_ngrams<F>(word_lower: &str, alpha: usize, bi: &[i16], tri: &[i16], idx_fn: F) -> (f32, f32)
where
    F: Fn(char) -> Option<usize>,
{
    let mut seq = [0usize; 68];
    let mut len = 2usize; // two leading boundaries (0, 0)
    for ch in word_lower.chars() {
        if len >= 66 {
            break;
        }
        let Some(idx) = idx_fn(ch) else {
            return (-12.0, -15.0);
        };
        seq[len] = idx;
        len += 1;
    }
    if len <= 2 {
        return (-12.0, -15.0);
    }
    seq[len] = 0; // trailing boundary
    len += 1;

    let mut sum = 0.0_f32;
    let mut count = 0usize;
    let mut min_tri = 0.0_f32;

    for i in 0..(len - 2) {
        let a = seq[i];
        let b = seq[i + 1];
        let c = seq[i + 2];
        let t = tri[(a * alpha + b) * alpha + c] as f32 / 100.0;
        let bi_v = bi[b * alpha + c] as f32 / 100.0;
        let combined = 0.8 * t + 0.2 * bi_v;
        sum += combined;
        if count == 0 || t < min_tri {
            min_tri = t;
        }
        count += 1;
    }

    if count == 0 {
        (-12.0, -15.0)
    } else {
        (sum / count as f32, min_tri)
    }
}
