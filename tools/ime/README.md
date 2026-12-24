# Pinyin dictionary generator

Builds `assets/ime/pinyin.bin` (embedded by `src/ime.rs`). Developer tool, Rust
std only; it calls the system `iconv` for the GB 2312 table, which is what keeps
the list to simplified characters. Only needed when the word list changes.

```bash
rustc --edition 2021 -O tools/ime/gen.rs -o /tmp/ime-gen
/tmp/ime-gen dict.txt pinyin.txt large_pinyin.txt tools/ime/extra.txt assets/ime/pinyin.bin
cargo test ime:: -- --nocapture    # prints the sentence accuracy
```

| input | from (MIT) |
| --- | --- |
| `dict.txt` | <https://github.com/fxsjy/jieba> `jieba/dict.txt` |
| `pinyin.txt` | <https://github.com/mozillazg/pinyin-data> |
| `large_pinyin.txt` | <https://github.com/mozillazg/phrase-pinyin-data> |
| `extra.txt` | this directory: words the base list lacks or underrates |

`sentences.txt` holds the test sentences. Notices: `assets/ime/LICENSES.txt`.
