# Third-Party Licenses & Notices

`rasklad` itself is licensed under the MIT License (`LICENSE`).

## Embedded Linguistic Data

### hermitdave/FrequencyWords (2018 Russian & English frequency lists)
- Source: https://github.com/hermitdave/FrequencyWords
- Commit: `525f9b560de45753a5ea01069454e72e9aa541c6`
- Files used: `content/2018/ru/ru_full.txt`, `content/2018/en/en_full.txt`
- Content license: Creative Commons Attribution-ShareAlike 4.0 International (CC BY-SA 4.0)
- Code license (upstream generator): MIT License
- Modifications made by `rasklad`: filtered to lowercase alphabetic wordforms (top 120,000 RU,
  top 80,000 EN), folded Russian `ё` → `е` for FST keys, removed obvious cross-layout subtitle noise,
  quantized log-frequencies to 1..1000 ranks, and computed smoothed 2-gram/3-gram character tables.

## Rust Crate Dependencies

Direct and transitive Rust crates are declared in `Cargo.toml` / `Cargo.lock` and retain their
respective permissive open-source licenses (MIT / Apache-2.0 / Unlicense / BSD).
