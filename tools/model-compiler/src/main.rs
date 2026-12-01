use fst::MapBuilder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;

const EN_ALPHA: usize = 27; // 0 = boundary, 1..=26 = 'a'..='z'
const RU_ALPHA: usize = 33; // 0 = boundary, 1..=32 = 'а'..='я' (ё folded to е)
const MAGIC: &[u8; 8] = b"RKLNG001";

const MAX_RU_WORDS: usize = 120_000;
const MAX_EN_WORDS: usize = 80_000;

#[derive(Serialize)]
struct FileDigest {
    bytes: u64,
    sha256: String,
}

#[derive(Serialize)]
struct Manifest {
    upstream_frequency_words_commit: String,
    ru_words_count: usize,
    en_words_count: usize,
    inputs: BTreeMap<String, FileDigest>,
    outputs: BTreeMap<String, FileDigest>,
}

fn sha256_file(path: &PathBuf) -> FileDigest {
    let mut f =
        File::open(path).unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()));
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = f
            .read(&mut buf)
            .unwrap_or_else(|e| panic!("failed reading {}: {e}", path.display()));
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    FileDigest { bytes, sha256: hex }
}

fn en_idx(ch: char) -> Option<usize> {
    if ch.is_ascii_lowercase() {
        Some((ch as u8 - b'a') as usize + 1)
    } else {
        None
    }
}

fn ru_idx(ch: char) -> Option<usize> {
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

fn fold_ru(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c == 'ё' { 'е' } else { c })
        .collect()
}

fn load_lines(path: &PathBuf) -> Vec<String> {
    let f = File::open(path).unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()));
    let mut out = Vec::new();
    for (line_no, line_res) in BufReader::new(f).lines().enumerate() {
        let line = line_res.unwrap_or_else(|e| {
            panic!(
                "I/O or UTF-8 error reading {} at line {}: {e}",
                path.display(),
                line_no + 1
            )
        });
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn parse_freq_file(
    path: &PathBuf,
    is_ru: bool,
    max_words: usize,
) -> (BTreeMap<String, u64>, Vec<(String, u64)>) {
    let f = File::open(path).unwrap_or_else(|e| panic!("failed to open {}: {e}", path.display()));
    let reader = BufReader::new(f);
    let mut raw: Vec<(String, u64)> = Vec::with_capacity(max_words + 1024);
    let mut best_freq: BTreeMap<String, u64> = BTreeMap::new();

    for (line_no, line_res) in reader.lines().enumerate() {
        let line = line_res.unwrap_or_else(|e| {
            panic!(
                "I/O or UTF-8 error reading corpus {} at line {}: {e}",
                path.display(),
                line_no + 1
            )
        });
        let mut parts = line.split_whitespace();
        let Some(word) = parts.next() else { continue };
        let Some(freq_str) = parts.next() else {
            continue;
        };
        let Ok(freq) = freq_str.parse::<u64>() else {
            continue;
        };
        if freq < 5 {
            continue;
        }
        let norm = if is_ru {
            fold_ru(word)
        } else {
            word.to_ascii_lowercase()
        };
        let char_count = norm.chars().count();
        if !(2..=32).contains(&char_count) {
            continue;
        }
        let valid = if is_ru {
            norm.chars().all(|c| ru_idx(c).is_some())
        } else {
            norm.chars().all(|c| en_idx(c).is_some())
        };
        if !valid {
            continue;
        }
        let entry = best_freq.entry(norm).or_insert(0);
        *entry = entry.saturating_add(freq);
        if best_freq.len() >= max_words + 20_000 {
            break;
        }
    }

    let mut ranked: Vec<(String, u64)> = best_freq.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(max_words);

    let max_log = ranked
        .first()
        .map(|(_, f)| (*f as f64).ln_1p())
        .unwrap_or(1.0);
    let min_log = ranked
        .last()
        .map(|(_, f)| (*f as f64).ln_1p())
        .unwrap_or(0.0);
    let span = (max_log - min_log).max(1e-6);

    let mut map = BTreeMap::new();
    for (word, freq) in &ranked {
        let score = (((*freq as f64).ln_1p() - min_log) / span * 950.0 + 50.0).round() as u64;
        map.insert(word.clone(), score.clamp(50, 1000));
        raw.push((word.clone(), *freq));
    }
    (map, raw)
}

fn build_ngrams<F>(words: &[(String, u64)], alpha: usize, idx_fn: F) -> (Vec<i16>, Vec<i16>)
where
    F: Fn(char) -> Option<usize>,
{
    let mut bi = vec![0.0_f64; alpha * alpha];
    let mut tri = vec![0.0_f64; alpha * alpha * alpha];

    for (word, freq) in words {
        let w = (*freq as f64).powf(0.42);
        let mut seq = Vec::with_capacity(word.len() + 2);
        seq.push(0usize);
        for ch in word.chars() {
            if let Some(i) = idx_fn(ch) {
                seq.push(i);
            }
        }
        seq.push(0usize);
        if seq.len() < 3 {
            continue;
        }
        for win in seq.windows(2) {
            bi[win[0] * alpha + win[1]] += w;
        }
        let mut ext = Vec::with_capacity(seq.len() + 1);
        ext.push(0usize);
        ext.extend_from_slice(&seq);
        for win in ext.windows(3) {
            tri[(win[0] * alpha + win[1]) * alpha + win[2]] += w;
        }
    }

    let mut bi_log = vec![0_i16; alpha * alpha];
    let mut bi_prob = vec![0.0_f64; alpha * alpha];
    let alpha_bi = 0.25_f64;
    for a in 0..alpha {
        let row_sum: f64 = (0..alpha).map(|b| bi[a * alpha + b]).sum();
        let denom = row_sum + alpha_bi * (alpha as f64);
        for b in 0..alpha {
            let p = (bi[a * alpha + b] + alpha_bi) / denom;
            bi_prob[a * alpha + b] = p;
            let val = (p.ln() * 100.0).round().clamp(-1500.0, 0.0) as i16;
            bi_log[a * alpha + b] = val;
        }
    }

    let mut tri_log = vec![0_i16; alpha * alpha * alpha];
    let alpha_tri = 0.08_f64;
    for a in 0..alpha {
        for b in 0..alpha {
            let base = (a * alpha + b) * alpha;
            let row_sum: f64 = (0..alpha).map(|c| tri[base + c]).sum();
            let denom = row_sum + alpha_tri * (alpha as f64);
            for c in 0..alpha {
                let p_tri = (tri[base + c] + alpha_tri) / denom;
                let p_interp = 0.85 * p_tri + 0.15 * bi_prob[b * alpha + c];
                let val = (p_interp.ln() * 100.0).round().clamp(-1500.0, 0.0) as i16;
                tri_log[base + c] = val;
            }
        }
    }

    (bi_log, tri_log)
}

fn write_fst(path: &PathBuf, map: &BTreeMap<String, u64>) {
    let wtr = BufWriter::new(
        File::create(path).unwrap_or_else(|e| panic!("failed to create {}: {e}", path.display())),
    );
    let mut build = MapBuilder::new(wtr).expect("failed to init FST builder");
    for (k, v) in map {
        build.insert(k.as_bytes(), *v).expect("FST insert failed");
    }
    build.finish().expect("FST finish failed");
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| ".".to_string()));
    let raw_dir = root.join("data/raw");
    let curated_dir = root.join("data/curated");
    let out_dir = root.join("crates/rasklad-core/data");
    fs::create_dir_all(&out_dir).expect("create output dir");

    let ru_raw_path = raw_dir.join("ru_full.txt");
    let en_raw_path = raw_dir.join("en_full.txt");

    let mut inputs = BTreeMap::new();
    inputs.insert(
        "data/raw/ru_full.txt".to_string(),
        sha256_file(&ru_raw_path),
    );
    inputs.insert(
        "data/raw/en_full.txt".to_string(),
        sha256_file(&en_raw_path),
    );
    inputs.insert(
        "data/curated/slang_ru.txt".to_string(),
        sha256_file(&curated_dir.join("slang_ru.txt")),
    );
    inputs.insert(
        "data/curated/slang_en.txt".to_string(),
        sha256_file(&curated_dir.join("slang_en.txt")),
    );
    inputs.insert(
        "data/curated/cli_tech_keep.txt".to_string(),
        sha256_file(&curated_dir.join("cli_tech_keep.txt")),
    );

    let (mut ru_map, ru_raw) = parse_freq_file(&ru_raw_path, true, MAX_RU_WORDS);
    let (mut en_map, en_raw) = parse_freq_file(&en_raw_path, false, MAX_EN_WORDS);

    for word in load_lines(&curated_dir.join("slang_ru.txt")) {
        let norm = fold_ru(&word);
        if norm.chars().count() >= 2 && norm.chars().all(|c| ru_idx(c).is_some()) {
            let entry = ru_map.entry(norm).or_insert(0);
            *entry = (*entry).max(720);
        }
    }

    for word in load_lines(&curated_dir.join("slang_en.txt")) {
        let norm = word.to_ascii_lowercase();
        if norm.len() >= 2 && norm.chars().all(|c| en_idx(c).is_some()) {
            let entry = en_map.entry(norm).or_insert(0);
            *entry = (*entry).max(720);
        }
    }

    let cli_keep: HashSet<String> = load_lines(&curated_dir.join("cli_tech_keep.txt"))
        .into_iter()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    for word in &cli_keep {
        if word.len() >= 2 && word.chars().all(|c| en_idx(c).is_some()) {
            let entry = en_map.entry(word.clone()).or_insert(0);
            *entry = (*entry).max(880);
        }
    }

    let known_en_noise = [
        "nen", "rfr", "ghbdtn", "ltkf", "xnj", "djn", "nfr", "ytn", "vyt",
    ];
    for junk in known_en_noise {
        if !cli_keep.contains(junk) {
            if let Some(&w) = en_map.get(junk) {
                if w < 500 {
                    en_map.remove(junk);
                }
            }
        }
    }

    let ru_fst_path = out_dir.join("ru_words.fst");
    let en_fst_path = out_dir.join("en_words.fst");
    let ngrams_path = out_dir.join("ngrams.bin");

    write_fst(&ru_fst_path, &ru_map);
    write_fst(&en_fst_path, &en_map);

    let (en_bi, en_tri) = build_ngrams(&en_raw, EN_ALPHA, en_idx);
    let (ru_bi, ru_tri) = build_ngrams(&ru_raw, RU_ALPHA, ru_idx);

    {
        let mut f = BufWriter::new(File::create(&ngrams_path).expect("create ngrams.bin"));
        f.write_all(MAGIC).expect("write magic");
        f.write_all(&[EN_ALPHA as u8, RU_ALPHA as u8, 0, 0, 0, 0, 0, 0])
            .expect("write header");
        for slice in [&en_bi, &en_tri, &ru_bi, &ru_tri] {
            for &v in slice {
                f.write_all(&v.to_le_bytes()).expect("write i16");
            }
        }
        f.flush().expect("flush ngrams.bin");
    }

    let mut outputs = BTreeMap::new();
    let ru_digest = sha256_file(&ru_fst_path);
    let en_digest = sha256_file(&en_fst_path);
    let ng_digest = sha256_file(&ngrams_path);
    println!(
        "Built models: RU={} words ({} KB), EN={} words ({} KB), ngrams={} KB",
        ru_map.len(),
        ru_digest.bytes / 1024,
        en_map.len(),
        en_digest.bytes / 1024,
        ng_digest.bytes / 1024,
    );
    outputs.insert(
        "crates/rasklad-core/data/ru_words.fst".to_string(),
        ru_digest,
    );
    outputs.insert(
        "crates/rasklad-core/data/en_words.fst".to_string(),
        en_digest,
    );
    outputs.insert("crates/rasklad-core/data/ngrams.bin".to_string(), ng_digest);

    let manifest = Manifest {
        upstream_frequency_words_commit: "525f9b560de45753a5ea01069454e72e9aa541c6".to_string(),
        ru_words_count: ru_map.len(),
        en_words_count: en_map.len(),
        inputs,
        outputs,
    };
    fs::write(
        root.join("data/MANIFEST.json"),
        serde_json::to_string_pretty(&manifest).expect("serialize manifest") + "\n",
    )
    .expect("write MANIFEST.json");
}
