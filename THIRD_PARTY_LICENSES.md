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

Direct and transitive Rust crates are declared in `Cargo.toml` and `Cargo.lock`. Most dependencies
are dual-licensed under MIT OR Apache-2.0 (or Unlicense). For crates distributed under MIT-only
terms (or requiring preservation of copyright notices in binary distributions), the corresponding
copyright notices are reproduced below together with the MIT permission notice:

- `aho-corasick`, `fst`, `memchr` (Unlicense OR MIT): Copyright (c) 2015 Andrew Gallant
- `bitvec`, `wyz` (MIT): Copyright (c) 2018 myrrlyn (Alexander Payne)
- `funty` (MIT): Copyright (c) 2020 myrrlyn (Alexander Payne)
- `bytes`, `slab` (MIT): Copyright (c) 2018–2019 Carl Lerche
- `mio` (MIT): Copyright (c) 2014 Carl Lerche and other MIO contributors
- `nix` (MIT): Copyright (c) 2015 Carl Lerche + nix-rust Authors
- `generic-array` (MIT): Copyright (c) 2015 Bartłomiej Kamiński
- `matchers`, `sharded-slab` (MIT): Copyright (c) 2019 Eliza Weisman
- `memoffset` (MIT): Copyright (c) 2017 Gilad Naaman
- `nu-ansi-term` (MIT): Copyright (c) 2014 Benjamin Sago; Copyright (c) 2021-2022 The Nushell Project Developers
- `radium` (MIT): Copyright (c) 2019 kneecaw (Nika Layzell)
- `strsim` (MIT): Copyright (c) 2015 Danny Guo; Copyright (c) 2016 Titus Wormer
- `tap` (MIT): Copyright (c) 2017 Elliot Linder
- `tokio`, `tokio-macros`, `tracing`, `tracing-attributes`, `tracing-core`, `tracing-log`, `tracing-subscriber` (MIT): Copyright (c) 2019 Yoshua Wuyts; Copyright (c) Tokio Contributors
- `uds_windows` (MIT): Copyright (c) Microsoft Corporation. All rights reserved.
- `wayland-backend`, `wayland-client`, `wayland-scanner`, `wayland-sys` (MIT): Copyright (c) 2015 Elinor Berger
- `zbus`, `zbus_macros`, `zbus_names`, `zvariant`, `zvariant_derive`, `zvariant_utils` (MIT): Copyright (c) 2024 Zeeshan Ali Khan & zbus contributors
- `zcheapstr` (MIT): Copyright (c) 2026 Zeeshan Ali Khan & zcheapstr contributors
- `endi`, `quick-xml`, `valuable`, `winnow`, `zmij` (MIT): Copyright (c) their respective authors
- `objc2`, `objc2-foundation`, `objc2-app-kit` (MIT): Copyright (c) 2022–2025 Mads Marquart & objc2 contributors
- `rtrb` (MIT OR Apache-2.0): Copyright (c) 2020 Matthias Geier
- `ksni` (Unlicense): Public domain dedication

### Standard MIT License Permission Notice

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
