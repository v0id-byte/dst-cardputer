//! Builds `assets/ime/pinyin.bin`, the dictionary embedded by `src/ime.rs`.
//! Offline developer tool, std only; see README.md in this directory.
//!
//!   rustc -O tools/ime/gen.rs -o /tmp/ime-gen
//!   /tmp/ime-gen <jieba dict.txt> <pinyin-data pinyin.txt> \
//!       <phrase-pinyin-data large_pinyin.txt> tools/ime/extra.txt assets/ime/pinyin.bin

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;

/// Longest dictionary word, in characters.
const MAX_WORD: usize = 8;
/// Simplified characters in everyday use that GB 2312 lacks.
const EXTRA_CHARS: &str = "啰喆镕堃昇玥珺焗煊";
/// Default reading of characters whose first listed reading is not the one
/// people type, or whose particle reading is missing: `char reading share`.
const READINGS: &[(char, &[(&str, f64)])] = &[
    ('地', &[("de", 0.7), ("di", 0.3)]),
    ('得', &[("de", 0.9), ("dei", 0.1)]),
    ('长', &[("chang", 0.6), ("zhang", 0.4)]),
    ('嗯', &[("en", 1.0)]),
    ('谁', &[("shei", 0.6), ("shui", 0.4)]),
    ('哪', &[("na", 0.95), ("nei", 0.05)]),
    ('那', &[("na", 0.95), ("nei", 0.05)]),
    ('这', &[("zhe", 0.97), ("zhei", 0.03)]),
    ('着', &[("zhe", 0.97), ("zhao", 0.03)]),
    ('没', &[("mei", 0.98), ("mo", 0.02)]),
    ('还', &[("hai", 0.95), ("huan", 0.05)]),
    ('都', &[("dou", 0.96), ("du", 0.04)]),
    ('了', &[("le", 0.98), ("liao", 0.02)]),
    ('和', &[("he", 0.99), ("huo", 0.01)]),
    ('给', &[("gei", 0.99), ("ji", 0.01)]),
    ('说', &[("shuo", 1.0)]),
    ('不', &[("bu", 1.0)]),
    ('一', &[("yi", 1.0)]),
    ('个', &[("ge", 1.0)]),
    ('什', &[("shen", 0.9), ("shi", 0.1)]),
    ('么', &[("me", 1.0)]),
    ('吗', &[("ma", 1.0)]),
    ('吧', &[("ba", 1.0)]),
    ('呢', &[("ne", 0.98), ("ni", 0.02)]),
    ('啊', &[("a", 1.0)]),
    ('哦', &[("o", 1.0)]),
    ('噢', &[("o", 1.0)]),
    ('哟', &[("yo", 1.0)]),
    ('行', &[("xing", 0.7), ("hang", 0.3)]),
    ('重', &[("zhong", 0.5), ("chong", 0.5)]),
    ('只', &[("zhi", 1.0)]),
    ('为', &[("wei", 1.0)]),
];

/// Strip tone marks; `ü` becomes `v`. None for anything that is not a normal
/// syllable (`ng`, `hm`, `ê`...).
fn plain(reading: &str) -> Option<String> {
    let mut out = String::new();
    for c in reading.trim().chars() {
        out.push(match c {
            'ā' | 'á' | 'ǎ' | 'à' => 'a',
            'ē' | 'é' | 'ě' | 'è' => 'e',
            'ī' | 'í' | 'ǐ' | 'ì' => 'i',
            'ō' | 'ó' | 'ǒ' | 'ò' => 'o',
            'ū' | 'ú' | 'ǔ' | 'ù' => 'u',
            'ǖ' | 'ǘ' | 'ǚ' | 'ǜ' | 'ü' => 'v',
            'ń' | 'ň' | 'ǹ' => 'n',
            'ḿ' => 'm',
            'a'..='z' => c,
            _ => return None,
        });
    }
    out.contains(['a', 'e', 'i', 'o', 'u', 'v']).then_some(out)
}

/// The GB 2312 hanzi, decoded by the system `iconv`: the "simplified only"
/// filter.
fn gb2312() -> HashSet<char> {
    let mut bytes = Vec::new();
    for hi in 0xB0..=0xF7u8 {
        for lo in 0xA1..=0xFEu8 {
            if hi != 0xD7 || lo <= 0xF9 {
                bytes.extend([hi, lo]);
            }
        }
    }
    let mut child = std::process::Command::new("iconv")
        .args(["-f", "GB2312", "-t", "UTF-8"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("iconv is required");
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    let set: HashSet<char> = String::from_utf8(out.stdout).unwrap().chars().collect();
    assert_eq!(set.len(), 6763, "unexpected GB 2312 table");
    set.into_iter().chain(EXTRA_CHARS.chars()).collect()
}

/// 10 * log2(count), one byte.
fn weight(freq: f64) -> u8 {
    ((freq + 1.0).log2() * 10.0).round().clamp(0.0, 255.0) as u8
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [jieba, chars, phrases, extra, out] = args.as_slice() else {
        eprintln!("usage: gen <jieba> <pinyin-data> <phrase-pinyin-data> <extra> <out>");
        std::process::exit(2);
    };
    let read = |p: &String| std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {}", p, e));
    let allowed = gb2312();

    // Character readings, most common first.
    let mut readings: HashMap<char, Vec<String>> = HashMap::new();
    for line in read(chars).lines() {
        let Some((code, rest)) = line.strip_prefix("U+").and_then(|l| l.split_once(':')) else {
            continue;
        };
        let Some(ch) = u32::from_str_radix(code, 16).ok().and_then(char::from_u32) else {
            continue;
        };
        if !allowed.contains(&ch) {
            continue;
        }
        let list = readings.entry(ch).or_default();
        for r in rest.split('#').next().unwrap_or("").split(',') {
            if let Some(p) = plain(r) {
                if !list.contains(&p) {
                    list.push(p);
                }
            }
        }
    }
    for (ch, list) in READINGS {
        readings.insert(*ch, list.iter().map(|(r, _)| r.to_string()).collect());
    }

    // Phrase readings (a phrase may be listed with more than one).
    let mut phrase: HashMap<String, Vec<Vec<String>>> = HashMap::new();
    for line in read(phrases).lines() {
        let Some((word, rest)) = line.split_once(':') else { continue };
        let syl: Option<Vec<String>> = rest
            .split('#')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .map(plain)
            .collect();
        let Some(syl) = syl else { continue };
        if syl.len() == word.chars().count() {
            let e = phrase.entry(word.to_string()).or_default();
            if !e.contains(&syl) {
                e.push(syl);
            }
        }
    }

    // Words with counts: jieba, then the hand-written additions.
    let mut words: HashMap<String, f64> = HashMap::new();
    for line in read(jieba).lines() {
        let mut it = line.split_whitespace();
        let (Some(w), Some(f)) = (it.next(), it.next().and_then(|f| f.parse::<f64>().ok())) else {
            continue;
        };
        let tag = it.next().unwrap_or("");
        let n = w.chars().count();
        if n > MAX_WORD || !w.chars().all(|c| allowed.contains(&c)) {
            continue;
        }
        // Names of people crowd out ordinary words with the same reading.
        let f = if n > 1 && tag.starts_with("nr") { f * 0.2 } else { f };
        if (n == 2 && f >= 1.0) || n == 1 || f > 3.0 {
            words.insert(w.to_string(), f);
        }
    }
    for line in read(extra).lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let mut it = line.split_whitespace();
        let (Some(w), Some(f)) = (it.next(), it.next()) else { continue };
        let f: f64 = f.parse().unwrap_or_else(|_| panic!("bad count: {line}"));
        assert!(w.chars().all(|c| allowed.contains(&c)), "not simplified: {line}");
        let syl: Vec<String> = it.map(str::to_string).collect();
        if !syl.is_empty() {
            assert_eq!(syl.len(), w.chars().count(), "bad reading: {line}");
            phrase.insert(w.to_string(), vec![syl]);
        }
        let e = words.entry(w.to_string()).or_default();
        *e = e.max(f);
    }

    // Reading of every word, and how often each character uses each reading
    // inside words.
    let mut use_count: HashMap<(char, String), f64> = HashMap::new();
    let mut spelled: Vec<(String, Vec<String>, f64)> = Vec::new();
    for (w, f) in &words {
        let cs: Vec<char> = w.chars().collect();
        if cs.len() == 1 {
            continue;
        }
        let default = || -> Option<Vec<String>> {
            cs.iter().map(|c| readings.get(c)?.first().cloned()).collect()
        };
        let mut options: Vec<Vec<String>> = phrase
            .get(w)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|syl| {
                cs.iter().zip(syl).all(|(c, s)| {
                    // A listed reading, or one of the overridden characters.
                    readings.get(c).is_some_and(|l| l.contains(s))
                        || READINGS.iter().any(|(k, _)| k == c)
                })
            })
            .collect();
        if options.is_empty() {
            options.extend(default());
        }
        for syl in options {
            for (c, s) in cs.iter().zip(&syl) {
                *use_count.entry((*c, s.clone())).or_default() += f;
            }
            spelled.push((w.clone(), syl, *f));
        }
    }

    // (syllable, char) -> count of the character on its own with that reading.
    let mut single: BTreeMap<String, BTreeMap<char, f64>> = BTreeMap::new();
    for (ch, list) in &readings {
        let alone = words.get(&ch.to_string()).copied().unwrap_or(0.0);
        let fixed = READINGS.iter().find(|(k, _)| k == ch).map(|(_, l)| *l);
        let inside: f64 = list
            .iter()
            .filter_map(|r| use_count.get(&(*ch, r.clone())))
            .sum();
        for (i, r) in list.iter().enumerate() {
            let used = use_count.get(&(*ch, r.clone())).copied().unwrap_or(0.0);
            let share = match fixed {
                Some(l) => l[i].1,
                None if list.len() == 1 => 1.0,
                None => {
                    let s = if inside > 0.0 { used / inside } else { 0.0 };
                    // The first listed reading is the default one.
                    if i == 0 { 0.3 + 0.7 * s } else { 0.7 * s }
                }
            };
            // An obsolete reading no word uses is left out.
            if share > 0.0 {
                *single.entry(r.clone()).or_default().entry(*ch).or_default() +=
                    alone * share + 0.05 * used;
            }
        }
    }
    // Every reading a word needs must exist, however rare on its own.
    for (w, syl, _) in &spelled {
        for (c, s) in w.chars().zip(syl) {
            single.entry(s.clone()).or_default().entry(c).or_insert(0.0);
        }
    }

    // Reading ids: characters grouped by syllable, syllables in ASCII order.
    let mut blob: Vec<u8> = b"DIM1".to_vec();
    let mut id: HashMap<(char, &str), u16> = HashMap::new();
    let mut table: Vec<(char, f64)> = Vec::new();
    let mut syl_no: HashMap<&str, usize> = HashMap::new();
    blob.extend((single.len() as u16).to_le_bytes());
    for (n, (syl, list)) in single.iter().enumerate() {
        syl_no.insert(syl, n);
        blob.push(syl.len() as u8);
        blob.extend(syl.bytes());
        blob.extend((table.len() as u16).to_le_bytes());
        for (c, f) in list {
            id.insert((*c, syl), table.len() as u16);
            table.push((*c, *f));
        }
    }
    blob.extend((table.len() as u16).to_le_bytes());
    for (c, _) in &table {
        blob.extend((*c as u16).to_le_bytes());
    }
    blob.extend(table.iter().map(|(_, f)| weight(*f)));

    // Word tables by length: records of n reading ids + weight, sorted by
    // syllables, heaviest first.
    let mut by_len: Vec<Vec<(Vec<usize>, u8, Vec<u16>)>> = vec![Vec::new(); MAX_WORD + 1];
    for (w, syl, f) in &spelled {
        let ids = w.chars().zip(syl).map(|(c, s)| id[&(c, s.as_str())]).collect();
        let nos = syl.iter().map(|s| syl_no[s.as_str()]).collect();
        by_len[syl.len()].push((nos, weight(*f), ids));
    }
    blob.push((MAX_WORD - 1) as u8);
    for (n, list) in by_len.iter_mut().enumerate().skip(2) {
        list.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
        blob.push(n as u8);
        blob.extend((list.len() as u32).to_le_bytes());
        for (_, w, ids) in list.iter() {
            for i in ids {
                blob.extend(i.to_le_bytes());
            }
            blob.push(*w);
        }
        eprintln!("{n} characters: {} words", list.len());
    }
    std::fs::write(out, &blob).unwrap();
    eprintln!("{} syllables, {} readings, {} bytes", single.len(), table.len(), blob.len());
    if std::env::var_os("IME_GEN_SYLLABLES").is_some() {
        eprintln!("{}", single.keys().cloned().collect::<Vec<_>>().join(" "));
    }
}
