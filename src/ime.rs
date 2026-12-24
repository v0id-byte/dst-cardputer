//! Built-in pinyin input method.
//!
//! `Ime::feed` takes one key event plus the text field being edited and either
//! consumes the key (composing, picking, full-width punctuation) or hands it
//! back; `preview` and `rows` say what to draw. Nothing here touches the
//! screen, so every text field of the TUI shares it with one call.
//!
//! The dictionary (`assets/ime/pinyin.bin`, built by `tools/ime/gen.rs`) is
//! searched in place: syllables are in ASCII order and every (syllable, char)
//! pair has a number in that order, so a full syllable *and* an abbreviation
//! ("zh", "n") are both one contiguous range of numbers.
//!
//! What the user picks is remembered in `~/.dst/ime_user.tsv` and ranks first
//! the next time.

use crate::KeyEvent;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Letters kept open at once; beyond that the start is converted for good.
const MAX_LETTERS: usize = 48;
/// Longest text remembered as one word.
const MAX_WORD: usize = 8;
/// log2 of the dictionary's total count: the cost of starting one more word.
const LOG_TOTAL: f32 = 25.8;
/// Weight of a learned phrase the dictionary does not have.
const LEARNED_WEIGHT: f32 = 8.0;
/// Learned entries kept, of each kind (words, word pairs).
const MAX_LEARNED: usize = 2000;
/// A habit is worth half after this many further picks.
const HALF_LIFE: f32 = 1500.0;
/// Picks between two saves while the line has not been sent.
const SAVE_EVERY: usize = 20;

// -------------------------------------------------------------- dictionary

struct Table {
    /// Syllables per word.
    n: usize,
    /// Records of `n` little-endian u16 reading numbers and a weight byte.
    data: &'static [u8],
}

impl Table {
    fn len(&self) -> usize {
        self.data.len() / (2 * self.n + 1)
    }
    fn rid(&self, i: usize, k: usize) -> u16 {
        let at = i * (2 * self.n + 1) + 2 * k;
        u16::from_le_bytes([self.data[at], self.data[at + 1]])
    }
    fn weight(&self, i: usize) -> u8 {
        self.data[i * (2 * self.n + 1) + 2 * self.n]
    }
    /// First index in `lo..hi` whose `k`-th reading is `>= rid`.
    fn lower(&self, (mut lo, mut hi): (usize, usize), k: usize, rid: u16) -> usize {
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.rid(mid, k) < rid {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
}

struct Dict {
    /// Syllable and its first reading number, in ASCII order.
    syl: Vec<(&'static str, u16)>,
    /// Character and weight of every reading.
    chars: &'static [u8],
    weights: &'static [u8],
    tables: Vec<Table>,
}

fn dict() -> &'static Dict {
    static DICT: OnceLock<Dict> = OnceLock::new();
    DICT.get_or_init(|| {
        let mut rest: &'static [u8] = include_bytes!("../assets/ime/pinyin.bin");
        let mut take = |n: usize| {
            let (head, tail) = rest.split_at(n);
            rest = tail;
            head
        };
        let u16_of = |b: &[u8]| u16::from_le_bytes([b[0], b[1]]);
        assert_eq!(take(4), b"DIM1");
        let mut syl = Vec::new();
        for _ in 0..u16_of(take(2)) {
            let len = take(1)[0] as usize;
            let name = std::str::from_utf8(take(len)).unwrap_or("");
            syl.push((name, u16_of(take(2))));
        }
        let n = u16_of(take(2)) as usize;
        let chars = take(2 * n);
        let weights = take(n);
        let tables = (0..take(1)[0])
            .map(|_| {
                let n = take(1)[0] as usize;
                let c = take(4);
                let count = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize;
                Table { n, data: take(count * (2 * n + 1)) }
            })
            .collect();
        Dict { syl, chars, weights, tables }
    })
}

impl Dict {
    fn char_of(&self, rid: u16) -> char {
        let at = rid as usize * 2;
        let code = u16::from_le_bytes([self.chars[at], self.chars[at + 1]]);
        char::from_u32(code as u32).unwrap_or('?')
    }
    /// First reading number of syllable `i` (or the end of the table).
    fn start(&self, i: usize) -> u16 {
        self.syl.get(i).map_or(self.weights.len() as u16, |s| s.1)
    }
    fn syl_of(&self, rid: u16) -> u16 {
        (self.syl.partition_point(|s| s.1 <= rid) - 1) as u16
    }
    fn find(&self, name: &str) -> Option<usize> {
        let name = match name {
            "lue" => "lve",
            "nue" => "nve",
            other => other,
        };
        self.syl.binary_search_by(|s| s.0.cmp(name)).ok()
    }
    /// Syllables starting with `prefix`.
    fn starting(&self, prefix: &str) -> (usize, usize) {
        let lo = self.syl.partition_point(|s| s.0 < prefix);
        let n = self.syl[lo..].iter().take_while(|s| s.0.starts_with(prefix)).count();
        (lo, lo + n)
    }

    /// The heaviest `cap` words spelled by `toks`, best first, as
    /// (weight, reading numbers).
    fn words(&self, toks: &[Token], cap: usize) -> Vec<(f32, Vec<u16>)> {
        let mut hits: Vec<(u8, usize)> = Vec::new();
        let first = toks[0];
        let best_first = |a: &(u8, usize), b: &(u8, usize)| b.0.cmp(&a.0).then(a.1.cmp(&b.1));
        let top = |mut hits: Vec<(u8, usize)>| {
            if hits.len() > cap {
                hits.select_nth_unstable_by(cap - 1, best_first);
                hits.truncate(cap);
            }
            hits.sort_unstable_by(best_first);
            hits
        };
        if toks.len() == 1 {
            hits.extend((first.lo..first.hi).map(|r| (self.weights[r as usize], r as usize)));
            return top(hits)
                .into_iter()
                .map(|(w, r)| (w as f32 / 10.0, vec![r as u16]))
                .collect();
        }
        let Some(t) = self.tables.iter().find(|t| t.n == toks.len()) else {
            return Vec::new();
        };
        // Sorted by syllables: narrow by bisection up to and including the
        // first abbreviated syllable, then filter.
        let mut range = (0, t.len());
        let mut k = 0;
        while k < toks.len() {
            range = (t.lower(range, k, toks[k].lo), t.lower(range, k, toks[k].hi));
            k += 1;
            if !toks[k - 1].full {
                break;
            }
        }
        hits.extend(
            (range.0..range.1)
                .filter(|&i| {
                    (k..toks.len()).all(|j| {
                        let r = t.rid(i, j);
                        toks[j].lo <= r && r < toks[j].hi
                    })
                })
                .map(|i| (t.weight(i), i)),
        );
        top(hits)
            .into_iter()
            .map(|(w, i)| (w as f32 / 10.0, (0..t.n).map(|j| t.rid(i, j)).collect()))
            .collect()
    }

    /// Dictionary weight of exactly this word.
    fn weight_of(&self, text: &str, syl: &[u16]) -> Option<f32> {
        let toks: Vec<Token> = syl
            .iter()
            .map(|s| Token {
                end: 0,
                lo: self.start(*s as usize),
                hi: self.start(*s as usize + 1),
                full: true,
            })
            .collect();
        self.words(&toks, usize::MAX)
            .into_iter()
            .find(|(_, r)| r.iter().map(|r| self.char_of(*r)).eq(text.chars()))
            .map(|(w, _)| w)
    }
}

// ------------------------------------------------------------ segmentation

/// One syllable of the typed letters, complete or abbreviated.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Token {
    /// Letter index after it.
    end: usize,
    /// Reading numbers it can stand for.
    lo: u16,
    hi: u16,
    full: bool,
}

#[derive(Clone, Debug)]
struct Seg {
    toks: Vec<Token>,
    cost: f32,
}

/// The most plausible ways to split `letters` into syllables, best first.
/// Empty when the letters cannot be pinyin. An apostrophe forces a boundary.
fn segment(letters: &str) -> Vec<Seg> {
    const KEEP: usize = 6;
    let d = dict();
    let n = letters.len();
    let mut at: Vec<Vec<Seg>> = vec![Vec::new(); n + 1];
    at[0].push(Seg { toks: Vec::new(), cost: 0.0 });
    for i in 0..n {
        let mut here = std::mem::take(&mut at[i]);
        if here.is_empty() {
            continue;
        }
        here.sort_by(|a, b| a.cost.total_cmp(&b.cost));
        here.truncate(KEEP);
        if letters.as_bytes()[i] == b'\'' {
            at[i + 1].extend(here);
            continue;
        }
        for j in i + 1..=n.min(i + 6) {
            let part = &letters[i..j];
            if part.ends_with('\'') {
                break;
            }
            let initial = matches!(part, "zh" | "ch" | "sh")
                || (part.len() == 1 && !matches!(part, "a" | "e" | "i" | "o" | "u" | "v"));
            let (cost, (lo, hi), full) = if let Some(s) = d.find(part) {
                (1.0, (s, s + 1), true)
            } else if initial {
                (3.0, d.starting(part), false)
            } else if j == n {
                // Still typing the last syllable.
                (2.0, d.starting(part), false)
            } else {
                continue;
            };
            if lo == hi {
                continue;
            }
            let tok = Token { end: j, lo: d.start(lo), hi: d.start(hi), full };
            for s in &here {
                let mut toks = s.toks.clone();
                toks.push(tok);
                at[j].push(Seg { toks, cost: s.cost + cost });
            }
        }
    }
    let mut out = std::mem::take(&mut at[n]);
    out.retain(|s| !s.toks.is_empty());
    out.sort_by(|a, b| a.cost.total_cmp(&b.cost));
    if let Some(best) = out.first().cloned() {
        // Letters that read as full syllables are not abbreviations.
        let spelled = best.toks.iter().all(|t| t.full);
        out.retain(|s| s.cost <= best.cost + 3.0 && (!spelled || s.toks.iter().all(|t| t.full)));
    }
    out.truncate(KEEP);
    out
}

// ------------------------------------------------------------ user habits

/// A decaying pick counter.
#[derive(Clone, Copy, Debug, Default)]
struct Habit {
    count: f32,
    last: u32,
}

impl Habit {
    fn now(&self, seq: u32) -> f32 {
        self.count * 0.5f32.powf(seq.saturating_sub(self.last) as f32 / HALF_LIFE)
    }
    fn hit(&mut self, seq: u32) {
        *self = Habit { count: self.now(seq) + 1.0, last: seq };
    }
}

#[derive(Clone, Debug)]
struct UserWord {
    text: String,
    syl: Vec<u16>,
    /// Dictionary weight, or `LEARNED_WEIGHT` for the user's own phrase.
    base: f32,
    habit: Habit,
}

#[derive(Clone, Debug)]
enum Learned {
    Word(String, Vec<u16>),
    Pair(String, String),
    Mode(bool),
}

#[derive(Default)]
struct User {
    seq: u32,
    zh: bool,
    words: Vec<UserWord>,
    pairs: HashMap<String, Vec<(String, Habit)>>,
}

impl User {
    fn parse(text: &str) -> User {
        let d = dict();
        let mut u = User::default();
        let num = |s: Option<&str>| s.and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let count = |s: Option<&str>| {
            let c = s.and_then(|s| s.parse::<f32>().ok()).unwrap_or(0.0);
            if c.is_finite() { c.clamp(0.0, 1000.0) } else { 0.0 }
        };
        for line in text.lines() {
            let mut f = line.split('\t');
            match f.next() {
                Some("seq") => u.seq = num(f.next()),
                Some("mode") => u.zh = f.next() == Some("zh"),
                Some("w") if u.words.len() < MAX_LEARNED => {
                    let (Some(text), Some(syl)) = (f.next(), f.next()) else { continue };
                    let syl: Option<Vec<u16>> =
                        syl.split(' ').map(|s| d.find(s).map(|i| i as u16)).collect();
                    let Some(syl) = syl else { continue };
                    if syl.len() != text.chars().count() || syl.len() > MAX_WORD {
                        continue;
                    }
                    let habit = Habit { count: count(f.next()), last: num(f.next()) };
                    let base = d.weight_of(text, &syl).unwrap_or(LEARNED_WEIGHT);
                    u.words.push(UserWord { text: text.to_string(), syl, base, habit });
                }
                Some("p") => {
                    let (Some(a), Some(b)) = (f.next(), f.next()) else { continue };
                    let habit = Habit { count: count(f.next()), last: num(f.next()) };
                    u.pairs.entry(a.to_string()).or_default().push((b.to_string(), habit));
                }
                _ => {}
            }
        }
        u
    }

    fn dump(&self) -> String {
        let d = dict();
        let mut out = String::from("# dst pinyin input: words you pick, newest use wins\n");
        out.push_str(&format!("seq\t{}\n", self.seq));
        out.push_str(&format!("mode\t{}\n", if self.zh { "zh" } else { "en" }));
        for w in &self.words {
            let syl: Vec<&str> = w.syl.iter().map(|s| d.syl[*s as usize].0).collect();
            out.push_str(&format!(
                "w\t{}\t{}\t{:.2}\t{}\n",
                w.text,
                syl.join(" "),
                w.habit.count,
                w.habit.last
            ));
        }
        for (a, list) in &self.pairs {
            for (b, h) in list {
                out.push_str(&format!("p\t{a}\t{b}\t{:.2}\t{}\n", h.count, h.last));
            }
        }
        out
    }

    fn apply(&mut self, ev: &Learned) {
        match ev {
            Learned::Mode(zh) => self.zh = *zh,
            Learned::Word(text, syl) => {
                self.seq += 1;
                let seq = self.seq;
                match self.words.iter_mut().find(|w| w.text == *text && w.syl == *syl) {
                    Some(w) => w.habit.hit(seq),
                    None => self.words.push(UserWord {
                        text: text.clone(),
                        syl: syl.clone(),
                        base: dict().weight_of(text, syl).unwrap_or(LEARNED_WEIGHT),
                        habit: Habit { count: 1.0, last: seq },
                    }),
                }
            }
            Learned::Pair(a, b) => {
                let seq = self.seq;
                let list = self.pairs.entry(a.clone()).or_default();
                match list.iter_mut().find(|p| p.0 == *b) {
                    Some(p) => p.1.hit(seq),
                    None => list.push((b.clone(), Habit { count: 1.0, last: seq })),
                }
            }
        }
    }

    /// Forget the least used entries beyond the limit.
    fn trim(&mut self) {
        let seq = self.seq;
        if self.words.len() > MAX_LEARNED {
            self.words.sort_by(|a, b| b.habit.now(seq).total_cmp(&a.habit.now(seq)));
            self.words.truncate(MAX_LEARNED);
        }
        let mut all: Vec<f32> = self.pairs.values().flatten().map(|p| p.1.now(seq)).collect();
        if all.len() > MAX_LEARNED {
            all.sort_by(|a, b| b.total_cmp(a));
            let floor = all[MAX_LEARNED - 1];
            let mut room = MAX_LEARNED;
            for list in self.pairs.values_mut() {
                list.retain(|p| {
                    let keep = room > 0 && p.1.now(seq) >= floor;
                    room -= usize::from(keep);
                    keep
                });
            }
            self.pairs.retain(|_, l| !l.is_empty());
        }
    }

    fn boost(&self, w: &UserWord) -> f32 {
        6.0 * (1.0 + w.habit.now(self.seq)).log2()
    }

    fn follows(&self, prev: Option<&str>, word: &str) -> f32 {
        prev.and_then(|p| self.pairs.get(p))
            .and_then(|l| l.iter().find(|p| p.0 == word))
            .map_or(0.0, |p| (5.0 * (1.0 + p.1.now(self.seq)).log2()).min(15.0))
    }
}

// -------------------------------------------------------------- candidates

type Word = (String, Vec<u16>);

#[derive(Clone, Debug)]
struct Cand {
    text: String,
    /// Letters of the composition it uses up.
    end: usize,
    /// The words it is made of; empty for literal letters.
    words: Vec<Word>,
    score: f32,
}

/// Words for exactly these syllables, habits included, best first.
fn lookup(user: &User, toks: &[Token], cap: usize) -> Vec<(f32, f32, Word)> {
    let d = dict();
    // (score, weight inside a sentence, word)
    let mut out: Vec<(f32, f32, Word)> = d
        .words(toks, cap)
        .into_iter()
        .map(|(w, rids)| {
            let text = rids.iter().map(|r| d.char_of(*r)).collect();
            (w, w, (text, rids.iter().map(|r| d.syl_of(*r)).collect()))
        })
        .collect();
    for w in user.words.iter().filter(|w| w.syl.len() == toks.len()) {
        let fits = w.syl.iter().zip(toks).all(|(s, t)| {
            let r = d.start(*s as usize);
            t.lo <= r && r < t.hi
        });
        if !fits {
            continue;
        }
        let boost = user.boost(w);
        // A favourite single character must not take over every sentence.
        let inside = if toks.len() == 1 { boost / 2.0 } else { boost };
        let word = (w.text.clone(), w.syl.clone());
        out.retain(|c| c.2 != word);
        out.push((w.base + boost, w.base + inside, word));
    }
    out.sort_by(|a, b| b.0.total_cmp(&a.0));
    out
}

/// Best ways to write a whole segmentation as a sequence of words.
fn sentences(user: &User, prev: Option<&str>, seg: &Seg) -> Vec<Cand> {
    const BEAM: usize = 4;
    let n = seg.toks.len();
    let mut at: Vec<Vec<(f32, Vec<Word>)>> = vec![Vec::new(); n + 1];
    at[0].push((0.0, Vec::new()));
    for i in 0..n {
        let mut here = std::mem::take(&mut at[i]);
        here.sort_by(|a, b| b.0.total_cmp(&a.0));
        here.truncate(BEAM);
        for len in 1..=MAX_WORD.min(n - i) {
            let toks = &seg.toks[i..i + len];
            for (_, w, word) in lookup(user, toks, BEAM + 1).into_iter().take(BEAM + 1) {
                // One letter says little about a lone character.
                let vague = if len == 1 && !toks[0].full { 4.0 } else { 0.0 };
                for (score, path) in &here {
                    let last = path.last().map(|w| w.0.as_str()).or(prev);
                    let score = score + w - LOG_TOTAL - vague + user.follows(last, &word.0);
                    let mut path = path.clone();
                    path.push(word.clone());
                    at[i + len].push((score, path));
                }
            }
        }
    }
    let mut done = std::mem::take(&mut at[n]);
    done.sort_by(|a, b| b.0.total_cmp(&a.0));
    done.truncate(3);
    done.into_iter()
        .map(|(score, words)| Cand {
            // Frequent characters side by side ("是是") are no rival to a word.
            score: score - seg.cost - if words.iter().all(|w| w.1.len() == 1) { 4.0 } else { 0.0 },
            text: words.iter().map(|w| w.0.as_str()).collect(),
            end: seg.toks[n - 1].end,
            words,
        })
        .collect()
}

fn candidates(user: &User, prev: Option<&str>, letters: &str, segs: &[Seg]) -> Vec<Cand> {
    let literal = Cand {
        text: letters.to_string(),
        end: letters.len(),
        words: Vec::new(),
        score: 0.0,
    };
    if letters.contains(|c: char| c.is_ascii_uppercase()) {
        return vec![literal];
    }
    let mut out: Vec<Cand> = Vec::new();
    let mut prefix = segs.to_vec();
    if segs.is_empty() {
        // Not pinyin ("git"): offer the letters, then what the start spells.
        out.push(literal);
        prefix = (1..letters.len()).rev().map(|n| segment(&letters[..n])).find(|s| !s.is_empty())
            .unwrap_or_default();
    }
    let word_cands = |toks: &[Token], cost: f32, cap: usize| -> Vec<Cand> {
        lookup(user, toks, cap)
            .into_iter()
            .map(|(score, _, word)| Cand {
                score: score - LOG_TOTAL - cost + user.follows(prev, &word.0),
                text: word.0.clone(),
                end: toks[toks.len() - 1].end,
                words: vec![word],
            })
            .collect()
    };
    // Everything that uses all the letters, best first.
    let mut whole: Vec<Cand> = Vec::new();
    for seg in segs {
        whole.extend(sentences(user, prev, seg));
        if seg.toks.len() <= MAX_WORD {
            whole.extend(word_cands(&seg.toks, seg.cost, 150));
        }
    }
    whole.sort_by(|a, b| b.score.total_cmp(&a.score));
    out.extend(whole);
    // Then the words the composition starts with, longest first.
    let longest = prefix.iter().map(|s| s.toks.len()).max().unwrap_or(0).min(MAX_WORD);
    for len in (1..=longest).rev() {
        let mut part: Vec<Cand> = Vec::new();
        let mut seen: Vec<&[Token]> = Vec::new();
        for seg in prefix.iter().filter(|s| s.toks.len() >= len) {
            let toks = &seg.toks[..len];
            if !seen.contains(&toks) {
                seen.push(toks);
                let cost = toks.iter().filter(|t| !t.full).count() as f32 * 3.0;
                part.extend(word_cands(toks, cost, if len == 1 { 150 } else { 20 }));
            }
        }
        part.sort_by(|a, b| b.score.total_cmp(&a.score));
        out.extend(part);
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|c| seen.insert((c.text.clone(), c.end)));
    out
}

// ------------------------------------------------------------- composition

/// The composition in progress. `Ime::suspend` lifts it out while a modal
/// with its own text field is up.
#[derive(Default)]
pub struct Comp {
    letters: String,
    /// Candidates already picked for the start of the composition, with the
    /// letters each one used.
    picks: Vec<(Cand, String)>,
    cands: Vec<Cand>,
    shown: String,
    sel: usize,
    /// First candidate of every page up to the current one.
    pages: Vec<usize>,
}

pub struct Ime {
    /// Chinese mode is on.
    pub zh: bool,
    /// Width of the candidate row.
    pub cols: usize,
    comp: Comp,
    pasting: bool,
    /// The word committed last, while the text still ends with it.
    prev: Option<String>,
    user: User,
    /// Learned since the last save.
    pending: Vec<Learned>,
    path: Option<PathBuf>,
}

impl Ime {
    /// `path` holds the learned words; `None` keeps them in memory (tests).
    pub fn new(path: Option<PathBuf>) -> Ime {
        let user = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| User::parse(&t))
            .unwrap_or_default();
        Ime {
            zh: user.zh,
            cols: 53,
            comp: Comp::default(),
            pasting: false,
            prev: None,
            user,
            pending: Vec::new(),
            path,
        }
    }

    pub fn composing(&self) -> bool {
        !self.comp.letters.is_empty()
    }

    pub fn toggle(&mut self) {
        self.zh = !self.zh;
        self.prev = None;
        self.learn(Learned::Mode(self.zh));
        self.save();
    }

    pub fn suspend(&mut self) -> Comp {
        self.prev = None;
        std::mem::take(&mut self.comp)
    }

    pub fn resume(&mut self, comp: Comp) {
        self.comp = comp;
    }

    /// Text shown at the cursor while composing: what has been picked so far,
    /// then the letters split into syllables.
    pub fn preview(&self) -> String {
        let picked: String = self.comp.picks.iter().map(|p| p.0.text.as_str()).collect();
        picked + &self.comp.shown
    }

    /// Handle one key for the field `buf` with the cursor at `cur`. Returns
    /// the key when the caller still has to act on it (it may already have
    /// changed the field). `plain` marks text that must stay as typed.
    pub fn feed(
        &mut self,
        ev: KeyEvent,
        buf: &mut Vec<char>,
        cur: &mut usize,
        max: usize,
        plain: bool,
    ) -> Option<KeyEvent> {
        let mut text = String::new();
        let out = self.key(ev, &buf[..*cur], plain, &mut text);
        for ch in text.chars().take(max.saturating_sub(buf.len())) {
            buf.insert(*cur, ch);
            *cur += 1;
        }
        // Punctuation that ended a composition depends on what was before it.
        if let (Some(KeyEvent::Char(b)), false) = (out, text.is_empty() || plain || self.pasting) {
            if let Some(p) = punct(b, &buf[..*cur]).filter(|_| self.zh) {
                self.prev = None;
                for ch in p.chars().take(max.saturating_sub(buf.len())) {
                    buf.insert(*cur, ch);
                    *cur += 1;
                }
                return None;
            }
        }
        out
    }

    fn key(
        &mut self,
        ev: KeyEvent,
        before: &[char],
        plain: bool,
        text: &mut String,
    ) -> Option<KeyEvent> {
        match ev {
            KeyEvent::PasteStart | KeyEvent::PasteEnd => {
                self.pasting = ev == KeyEvent::PasteStart;
                self.commit_raw(text);
                return None;
            }
            // Ctrl+Space (NUL) or Ctrl+G: the Cardputer Zero's launcher sends a
            // plain space for Ctrl+Space, so Ctrl+G is the key that works there.
            KeyEvent::Char(0 | 0x07) => {
                self.pasting = false;
                self.commit_raw(text);
                self.toggle();
                return None;
            }
            _ if self.pasting || !self.zh => return Some(ev),
            _ => {}
        }
        if self.composing() {
            return self.compose_key(ev, text);
        }
        if let KeyEvent::Char(b) = ev {
            if !plain && b.is_ascii_alphabetic() {
                self.comp.letters.push(b as char);
                self.refresh();
                return None;
            }
            if !plain {
                if let Some(p) = punct(b, before) {
                    self.prev = None;
                    text.push_str(p);
                    return None;
                }
            }
            if matches!(b, b'\r' | b'\n') {
                self.save();
            }
        }
        self.prev = None;
        Some(ev)
    }

    fn compose_key(&mut self, ev: KeyEvent, text: &mut String) -> Option<KeyEvent> {
        let literal = self.comp.letters.contains(|c: char| c.is_ascii_uppercase());
        let page = self.page();
        match ev {
            KeyEvent::Esc => self.comp = Comp::default(),
            KeyEvent::ShiftEnter | KeyEvent::Char(b'\r' | b'\n') => self.commit_raw(text),
            KeyEvent::Char(b' ') => self.pick(self.comp.sel, text),
            KeyEvent::Char(0x7f | 0x08) => self.backspace(),
            KeyEvent::Char(b)
                if b.is_ascii_alphabetic() || b == b'\'' || (literal && b.is_ascii_digit()) =>
            {
                if self.comp.letters.len() >= MAX_LETTERS {
                    self.convert_start();
                }
                if self.comp.letters.len() < MAX_LETTERS {
                    self.comp.letters.push(b as char);
                    self.refresh();
                }
            }
            KeyEvent::Char(b @ b'0'..=b'9') => {
                let i = page.0 + (b as usize).wrapping_sub(b'1' as usize).min(9);
                if i < page.1 {
                    self.pick(i, text);
                }
            }
            KeyEvent::Right if self.comp.sel + 1 < self.comp.cands.len() => {
                self.comp.sel += 1;
                if self.comp.sel >= page.1 {
                    self.comp.pages.push(page.1);
                }
            }
            KeyEvent::Left if self.comp.sel > 0 => {
                self.comp.sel -= 1;
                if self.comp.sel < page.0 {
                    self.comp.pages.pop();
                }
            }
            KeyEvent::Down | KeyEvent::PageDown | KeyEvent::Char(b'=') if !literal => {
                if page.1 < self.comp.cands.len() {
                    self.comp.pages.push(page.1);
                    self.comp.sel = page.1;
                }
            }
            KeyEvent::Up | KeyEvent::PageUp | KeyEvent::Char(b'-') if !literal => {
                if self.comp.pages.len() > 1 {
                    self.comp.pages.pop();
                    self.comp.sel = *self.comp.pages.last().unwrap_or(&0);
                }
            }
            // Ctrl-W / Ctrl-U: drop the composition, like any other word.
            KeyEvent::Char(0x17 | 0x15) => self.comp = Comp::default(),
            // Leaving: nothing half-typed may survive.
            KeyEvent::Char(0x03 | 0x04) => {
                self.comp = Comp::default();
                return Some(ev);
            }
            // Tab (talk), punctuation, text from elsewhere: take the
            // highlighted candidate first.
            KeyEvent::Char(0x09) | KeyEvent::Char(0x21..=0xff) => {
                self.commit_first(text);
                return Some(ev);
            }
            KeyEvent::Char(_) | KeyEvent::BackTab => return Some(ev),
            _ => {}
        }
        None
    }

    fn backspace(&mut self) {
        self.comp.letters.pop();
        if self.comp.letters.is_empty() {
            // Nothing left after a partial pick: take that pick back.
            if let Some((_, letters)) = self.comp.picks.pop() {
                self.comp.letters = letters;
            }
        }
        self.refresh();
    }

    /// Recompute the candidates for the current letters.
    fn refresh(&mut self) {
        let c = &mut self.comp;
        let segs = segment(&c.letters);
        let last = c.picks.last().and_then(|p| p.0.words.last()).map(|w| w.0.as_str());
        c.cands = if c.letters.is_empty() {
            Vec::new()
        } else {
            candidates(&self.user, last.or(self.prev.as_deref()), &c.letters, &segs)
        };
        c.shown = match segs.first() {
            Some(s) => {
                let mut from = 0;
                let parts: Vec<&str> = s
                    .toks
                    .iter()
                    .map(|t| c.letters[std::mem::replace(&mut from, t.end)..t.end].trim_matches('\''))
                    .collect();
                let tail = if c.letters.ends_with('\'') { "'" } else { "" };
                parts.join("'") + tail
            }
            None => c.letters.clone(),
        };
        c.sel = 0;
        c.pages = vec![0];
    }

    fn pick(&mut self, i: usize, text: &mut String) {
        let Some(cand) = self.comp.cands.get(i).cloned() else { return };
        let rest = self.comp.letters.split_off(cand.end);
        let used = std::mem::replace(&mut self.comp.letters, rest.trim_start_matches('\'').into());
        self.comp.picks.push((cand, used));
        if self.composing() {
            self.refresh();
        } else {
            self.finish(text);
        }
    }

    /// Make room in a very long composition: pick the word its best
    /// candidate starts with.
    fn convert_start(&mut self) {
        let c = &self.comp;
        let first = c.cands.first().map_or("", |c| c.text.as_str());
        let fits = |x: &Cand| {
            x.end < c.letters.len() && !x.words.is_empty() && first.starts_with(&x.text)
        };
        if let Some(i) = c.cands.iter().position(fits) {
            self.pick(i, &mut String::new());
        }
    }

    /// Pick highlighted candidates until nothing is left.
    fn commit_first(&mut self, text: &mut String) {
        while self.composing() {
            let left = self.comp.letters.len();
            self.pick(self.comp.sel, text);
            if self.comp.letters.len() >= left {
                self.commit_raw(text);
            }
        }
    }

    /// Commit what was picked plus the remaining letters as they are.
    fn commit_raw(&mut self, text: &mut String) {
        if self.composing() {
            let end = self.comp.letters.len();
            let letters = std::mem::take(&mut self.comp.letters);
            let raw = Cand { text: letters.clone(), end, words: Vec::new(), score: 0.0 };
            self.comp.picks.push((raw, letters));
            self.finish(text);
        }
    }

    /// Emit the finished composition and learn from it.
    fn finish(&mut self, text: &mut String) {
        let picks = std::mem::take(&mut self.comp).picks;
        let mut whole: Word = Default::default();
        for (cand, _) in &picks {
            text.push_str(&cand.text);
            whole.0.push_str(&cand.text);
            if cand.words.is_empty() {
                self.prev = None;
            }
            for (word, syl) in &cand.words {
                whole.1.extend(syl);
                self.learn(Learned::Word(word.clone(), syl.clone()));
                if let Some(prev) = self.prev.replace(word.clone()) {
                    self.learn(Learned::Pair(prev, word.clone()));
                }
            }
        }
        // Put together by hand: a phrase of the user's own.
        let n = whole.1.len();
        if picks.len() > 1 && n <= MAX_WORD && n == whole.0.chars().count() {
            self.prev = Some(whole.0.clone());
            self.learn(Learned::Word(whole.0, whole.1));
        }
        if self.pending.len() >= SAVE_EVERY {
            self.save();
        }
    }

    fn learn(&mut self, ev: Learned) {
        self.user.apply(&ev);
        self.pending.push(ev);
        self.user.trim();
    }

    /// Write what was learned since the last save. The file is read again
    /// first, so several running dst instances add up instead of overwriting
    /// each other.
    pub fn save(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let Some(path) = self.path.as_ref().filter(|_| !pending.is_empty()) else { return };
        if let Ok(text) = std::fs::read_to_string(path) {
            let mut user = User::parse(&text);
            pending.iter().for_each(|ev| user.apply(ev));
            user.trim();
            self.user = user;
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        if write_private(&tmp, &self.user.dump()).is_err() || std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Candidates `start..end` of the current page: as many as fit in one
    /// row, at most nine, at least one.
    fn page(&self) -> (usize, usize) {
        let start = *self.comp.pages.last().unwrap_or(&0);
        let room = self.cols.saturating_sub(2);
        let mut used = 0;
        let fit = self.comp.cands[start..]
            .iter()
            .take(9)
            .take_while(|c| {
                used += 2 + crate::dw(&c.text);
                used <= room + 1
            })
            .count();
        (start, (start + fit.max(1)).min(self.comp.cands.len()))
    }

    /// The candidate rows, with colours, each at most `cols` wide. One row,
    /// except for a sentence too long for it, which wraps.
    pub fn rows(&self) -> Vec<String> {
        if !self.composing() {
            return Vec::new();
        }
        let (start, end) = self.page();
        let mut rows = Vec::new();
        let mut row = String::new();
        let mut width = 0;
        let room = self.cols.saturating_sub(2).max(4);
        for i in start..end {
            let colour = if i == self.comp.sel { "\x1b[0;7m" } else { "\x1b[0m" };
            if i > start {
                row.push(' ');
                width += 1;
            }
            row.push_str(&format!("\x1b[0;36m{}{colour}", i - start + 1));
            width += 1;
            for ch in self.comp.cands[i].text.chars() {
                let w = crate::Scr::cw(ch);
                if width + w > room {
                    row.push_str("\x1b[0m");
                    rows.push(std::mem::replace(&mut row, format!(" {colour}")));
                    width = 1;
                }
                row.push(ch);
                width += w;
            }
            row.push_str("\x1b[0m");
        }
        // More pages: marks at the right edge.
        let more = (start > 0, end < self.comp.cands.len());
        if more.0 || more.1 {
            row.push_str(&" ".repeat(room.saturating_sub(width)));
            row.push_str("\x1b[90m");
            row.push(if more.0 { '<' } else { ' ' });
            row.push(if more.1 { '>' } else { ' ' });
            row.push_str("\x1b[0m");
        }
        rows.push(row);
        rows
    }
}

/// Typed text is private: owner-only from the first byte.
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

/// Text of the main prompt that stays as typed: shell commands, `@paths` and
/// commands, except the ones that take a sentence.
pub fn plain_line(input: &[char], cursor: usize) -> bool {
    match input.first() {
        Some('!') => return true,
        Some('/') => {
            let line: String = input[..cursor.min(input.len())].iter().collect();
            return !["/btw ", "/goal ", "/rename "].iter().any(|c| line.starts_with(c));
        }
        _ => {}
    }
    crate::shortcuts::at_token(input, cursor).is_some()
}

/// Full-width form of a punctuation key after `before`, or None to keep it:
/// after a digit or Latin text (`3.14`, `main.rs`, `foo(`), and for the
/// prompt's own prefixes at the start of the line.
fn punct(b: u8, before: &[char]) -> Option<&'static str> {
    let last = *before.last().unwrap_or(&' ');
    // Latin text just before, spaces aside.
    let word = before.iter().rev().find(|c| **c != ' ');
    let latin = word.is_some_and(|c| c.is_ascii_graphic());
    let open = |a: char, z: char| {
        let count = |x: char| before.iter().filter(|c| **c == x).count();
        count(a) > count(z)
    };
    Some(match b {
        b',' if !last.is_ascii_digit() => "，",
        b'.' if !last.is_ascii_graphic() => "。",
        b':' if !last.is_ascii_graphic() => "：",
        b'?' => "？",
        b'!' if !before.is_empty() => "！",
        b';' => "；",
        b'\\' if !latin => "、",
        b'"' if open('“', '”') => "”",
        b'"' if !latin => "“",
        b'\'' if open('‘', '’') => "’",
        b'\'' if !latin => "‘",
        b')' if open('（', '）') => "）",
        b'(' if !latin => "（",
        b']' if open('【', '】') => "】",
        b'[' if !latin => "【",
        b'>' if open('《', '》') => "》",
        b'<' if !latin => "《",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ime() -> Ime {
        let mut i = Ime::new(None);
        i.toggle();
        i
    }

    /// Type `keys` (`\x1b` = Esc) into an empty field; returns the field.
    fn run(ime: &mut Ime, keys: &str) -> String {
        let (mut buf, mut cur) = (Vec::new(), 0);
        for b in keys.bytes() {
            let ev = if b == 0x1b { KeyEvent::Esc } else { KeyEvent::Char(b) };
            if let Some(KeyEvent::Char(b)) = ime.feed(ev, &mut buf, &mut cur, 400, false) {
                if (0x20..0x7f).contains(&b) {
                    buf.insert(cur, b as char);
                    cur += 1;
                }
            }
        }
        buf.into_iter().collect()
    }

    fn top(ime: &mut Ime, keys: &str, n: usize) -> Vec<String> {
        run(ime, keys);
        let out = ime.comp.cands.iter().take(n).map(|c| c.text.clone()).collect();
        ime.suspend();
        out
    }

    fn position(ime: &mut Ime, keys: &str, word: &str) -> usize {
        top(ime, keys, usize::MAX).iter().position(|c| c == word).unwrap_or(usize::MAX)
    }

    fn split(letters: &str) -> Vec<String> {
        let mut ime = ime();
        run(&mut ime, letters);
        segment(letters)
            .iter()
            .map(|s| {
                let mut from = 0;
                let v: Vec<&str> = s
                    .toks
                    .iter()
                    .map(|t| &letters[std::mem::replace(&mut from, t.end)..t.end])
                    .collect();
                v.join(" ")
            })
            .collect()
    }

    #[test]
    fn letters_split_into_syllables() {
        assert_eq!(split("nihao")[0], "ni hao");
        assert_eq!(split("zhongguo")[0], "zhong guo");
        assert_eq!(split("nh"), ["n h"]);
        assert_eq!(split("nih")[0], "ni h");
        assert_eq!(split("nhao")[0], "n hao");
        assert_eq!(split("zhuangt")[0], "zhuang t");
        let xian = split("xian");
        assert_eq!(xian[0], "xian");
        assert!(xian.contains(&"xi an".to_string()), "{xian:?}");
        assert!(split("fangan").contains(&"fang an".to_string()));
        assert!(split("sh").contains(&"s h".to_string()));
        assert_eq!(split("xi'an")[0], "xi 'an");
        assert!(split("git").is_empty());
        assert!(split("v").is_empty());
    }

    #[test]
    fn full_and_abbreviated_pinyin_find_the_word() {
        let mut ime = ime();
        for keys in ["nihao", "nh", "nih", "nhao"] {
            assert_eq!(top(&mut ime, keys, 1), ["你好"], "{keys}");
        }
        assert_eq!(top(&mut ime, "bzd", 1), ["不知道"]);
        assert_eq!(top(&mut ime, "shujuku", 1), ["数据库"]);
        assert_eq!(top(&mut ime, "sjk", 1), ["数据库"]);
        assert_eq!(top(&mut ime, "nvhai", 1), ["女孩"]);
        assert_eq!(top(&mut ime, "celue", 1), ["策略"]);
        assert_eq!(top(&mut ime, "xi'an", 1), ["西安"]);
        assert!(position(&mut ime, "xian", "西安") < 30);
    }

    #[test]
    fn whole_sentences() {
        let mut ime = ime();
        let mut wrong = Vec::new();
        let all = include_str!("../tools/ime/sentences.txt");
        let mut n = 0;
        for line in all.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
            let (keys, want) = line.split_once(' ').unwrap();
            let got = top(&mut ime, keys, 1);
            n += 1;
            if got[0] != want {
                wrong.push(format!("{keys}: {} (want {want})", got[0]));
            }
        }
        println!("{} of {n} right\n{}", n - wrong.len(), wrong.join("\n"));
        assert!(wrong.len() * 5 <= n, "{} of {n} wrong: {wrong:#?}", wrong.len());
    }

    #[test]
    fn picking_paging_and_editing() {
        let mut ime = ime();
        assert_eq!(run(&mut ime, "nihao "), "你好");
        let second = top(&mut ime, "shi", 2)[1].clone();
        assert_eq!(run(&mut ime, "shi2"), second);
        // The next page starts where the first one ended.
        run(&mut ime, "shi");
        let (_, end) = ime.page();
        let want = ime.comp.cands[end].text.clone();
        assert_eq!(run(&mut ime, "=1"), want);
        run(&mut ime, "shi=-");
        assert_eq!(ime.page().0, 0);
        ime.suspend();
        // Backspace edits the letters, Esc drops them, Enter keeps them.
        assert_eq!(run(&mut ime, "nihaox\x7f "), "你好");
        assert_eq!(run(&mut ime, "nihao\x1b"), "");
        assert!(!ime.composing());
        assert_eq!(run(&mut ime, "nihao\r"), "nihao");
        assert_eq!(run(&mut ime, "n\x7f"), "");
        assert!(!ime.composing());
    }

    #[test]
    fn a_partial_pick_uses_only_its_syllables() {
        let mut ime = ime();
        let i = position(&mut ime, "nihaoma", "你");
        assert_ne!(i, usize::MAX);
        run(&mut ime, "nihaoma");
        let mut text = String::new();
        ime.pick(i, &mut text);
        assert_eq!((text.as_str(), ime.comp.letters.as_str()), ("", "haoma"));
        assert_eq!(ime.preview(), "你hao'ma");
        // Deleting past the rest takes the pick back.
        for _ in 0..5 {
            ime.backspace();
        }
        assert_eq!((ime.preview().as_str(), ime.comp.picks.len()), ("ni", 0));
        ime.suspend();
    }

    #[test]
    fn a_very_long_sentence_loses_nothing() {
        let mut ime = ime();
        let keys = "womenyiqilaijianchayixiazhegewenjianliyoumeiyoucuowu".repeat(3);
        let want = "我们一起来检查一下这个文件里有没有错误".repeat(3);
        assert_eq!(run(&mut ime, &(keys + " ")), want);
    }

    #[test]
    fn habits_move_words_forward() {
        let mut ime = ime();
        let word = "事实";
        assert_ne!(position(&mut ime, "shishi", word), 0);
        for _ in 0..2 {
            let i = position(&mut ime, "shishi", word);
            run(&mut ime, "shishi");
            ime.pick(i, &mut String::new());
        }
        assert_eq!(position(&mut ime, "shishi", word), 0);
        // The habit also counts for the abbreviation.
        assert!(position(&mut ime, "ss", word) < 3);
        // It fades once other words are used instead.
        ime.user.seq += 20 * HALF_LIFE as u32;
        assert_ne!(position(&mut ime, "shishi", word), 0);
    }

    #[test]
    fn hand_made_phrases_and_followers_are_learned() {
        let mut ime = ime();
        let mut text = String::new();
        run(&mut ime, "dengchuang");
        for ch in ["灯", "窗"] {
            let i = ime.comp.cands.iter().position(|c| c.text == ch).unwrap();
            ime.pick(i, &mut text);
        }
        assert_eq!(text, "灯窗");
        assert_eq!(top(&mut ime, "dengchuang", 1), ["灯窗"]);
        assert!(position(&mut ime, "dch", "灯窗") < 9);

        // After 修复 the user writes 仪式, not 意识 or 一时.
        ime.user = User::default();
        let before = position(&mut ime, "yishi", "仪式");
        ime.user.apply(&Learned::Pair("修复".into(), "仪式".into()));
        assert!(before > 0);
        assert_eq!(position(&mut ime, "yishi", "仪式"), before);
        ime.prev = Some("修复".into());
        run(&mut ime, "yishi");
        let after = ime.comp.cands.iter().position(|c| c.text == "仪式").unwrap();
        assert!(after < before, "{after} {before}");
    }

    #[test]
    fn learned_words_survive_a_restart_and_stay_bounded() {
        let dir = std::env::temp_dir().join(format!("dst-ime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ime_user.tsv");
        let _ = std::fs::remove_file(&path);
        let mut a = Ime::new(Some(path.clone()));
        let mut b = Ime::new(Some(path.clone()));
        a.toggle();
        let shi = |s: &str| (s.to_string(), vec![dict().find("shi").unwrap() as u16; 2]);
        for (ime, word) in [(&mut a, "实事"), (&mut b, "逝世")] {
            for _ in 0..3 {
                let (t, s) = shi(word);
                ime.learn(Learned::Word(t, s));
            }
            ime.save();
        }
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // Two instances add up; the mode is remembered.
        let mut c = Ime::new(Some(path.clone()));
        assert!(c.zh);
        let best = top(&mut c, "shishi", 2);
        assert!(best.contains(&"实事".to_string()) && best.contains(&"逝世".to_string()), "{best:?}");

        let old = c.user.words[0].text.clone();
        for i in 0..MAX_LEARNED + 50 {
            let ch = char::from_u32(0x4e00 + i as u32).unwrap();
            c.learn(Learned::Word(ch.to_string(), vec![0]));
            c.learn(Learned::Pair(ch.to_string(), "a".into()));
        }
        assert_eq!(c.user.words.len(), MAX_LEARNED);
        assert!(c.user.words.iter().any(|w| w.text == old), "used often, kept");
        assert!(c.user.pairs.values().map(Vec::len).sum::<usize>() <= MAX_LEARNED);
        // A damaged file is read as far as it makes sense.
        std::fs::write(&path, "w\t好\nw\t好\tzzz\t1\t1\nw\t好好\thao\t1\t1\nw\t好\thao\tnan\tx\n\u{0}").unwrap();
        assert_eq!(Ime::new(Some(path)).user.words.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn punctuation_is_full_width_only_in_chinese_text() {
        let mut ime = ime();
        assert_eq!(run(&mut ime, "nihao,"), "你好，");
        assert_eq!(run(&mut ime, "nihao ,shijie ."), "你好，世界。");
        assert_eq!(run(&mut ime, "3.14, 1,000"), "3.14, 1,000");
        assert_eq!(run(&mut ime, "nihao (nihao )\"nihao \""), "你好（你好）“你好”");
        assert_eq!(run(&mut ime, "main\r.rs\r"), "main.rs");
        assert_eq!(run(&mut ime, "https\r://"), "https://");
        assert_eq!(run(&mut ime, "!"), "!");
        assert_eq!(run(&mut ime, "nihao !"), "你好！");
        assert_eq!(run(&mut ime, "/"), "/");
    }

    #[test]
    fn latin_words_stay_latin() {
        let mut ime = ime();
        assert_eq!(run(&mut ime, "Rust "), "Rust");
        assert_eq!(run(&mut ime, "GPT4 "), "GPT4");
        assert_eq!(run(&mut ime, "git "), "git");
        assert_eq!(run(&mut ime, "2 3"), "2 3");
    }

    #[test]
    fn english_plain_text_and_pastes_pass_through() {
        let mut ime = ime();
        let chars = |s: &str| s.chars().collect::<Vec<char>>();
        for (line, plain) in [
            ("/mod", true),
            ("/model x", true),
            ("/btw ", false),
            ("!ls", true),
            ("看 @src", true),
            ("@src ", false),
            ("你好", false),
        ] {
            assert_eq!(plain_line(&chars(line), line.chars().count()), plain, "{line}");
        }
        let (mut buf, mut cur) = (chars("/m"), 2);
        let key = KeyEvent::Char(b'o');
        assert_eq!(ime.feed(key, &mut buf, &mut cur, 9, true), Some(key));
        assert_eq!(ime.feed(KeyEvent::PasteStart, &mut buf, &mut cur, 9, false), None);
        assert_eq!(ime.feed(key, &mut buf, &mut cur, 9, false), Some(key));
        assert_eq!(ime.feed(KeyEvent::PasteEnd, &mut buf, &mut cur, 9, false), None);
        assert_eq!(ime.feed(key, &mut buf, &mut cur, 9, false), None);
        assert!(ime.composing());
        // Ctrl+Space keeps the letters and switches off.
        ime.feed(KeyEvent::Char(0), &mut buf, &mut cur, 9, false);
        assert_eq!(buf, chars("/mo"));
        assert_eq!(ime.feed(key, &mut buf, &mut cur, 9, false), Some(key));
        // Tab commits, then reaches push-to-talk; the field limit holds.
        ime.toggle();
        ime.feed(KeyEvent::Char(b'n'), &mut buf, &mut cur, 3, false);
        let tab = KeyEvent::Char(9);
        assert_eq!(ime.feed(tab, &mut buf, &mut cur, 3, false), Some(tab));
        assert_eq!((buf.len(), ime.composing()), (3, false));
    }

    #[test]
    fn candidate_rows_fit_the_panel() {
        let mut ime = ime();
        for keys in ["shi", "nihao", "s", &"womenyiqilai".repeat(5), &"nhzg".repeat(12)] {
            run(&mut ime, keys);
            for _ in 0..30 {
                let (start, end) = ime.page();
                let rows = ime.rows();
                let shown: String = rows.iter().map(|r| crate::strip_ansi(r)).collect();
                for r in &rows {
                    assert!(crate::dw(&crate::strip_ansi(r)) <= 53, "{r}");
                }
                for c in &ime.comp.cands[start..end] {
                    let text = shown.replace(' ', "");
                    assert!(text.contains(&c.text), "{} missing in {shown}", c.text);
                }
                ime.compose_key(KeyEvent::Down, &mut String::new());
            }
            ime.suspend();
        }
    }

    /// `cargo test --release ime_speed -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn ime_speed() {
        let mut ime = ime();
        for keys in ["nh", "zgshzyxdxs", "bangwoxiufuzhegewenti", "zhshzhshzhshzhshzh", "ssssssssssssssss"] {
            let t = std::time::Instant::now();
            let mut worst = 0;
            for b in keys.bytes() {
                let k = std::time::Instant::now();
                ime.compose_key(KeyEvent::Char(b), &mut String::new());
                worst = worst.max(k.elapsed().as_micros());
            }
            println!("{keys}: {} us, worst key {worst} us", t.elapsed().as_micros());
            ime.suspend();
        }
    }
}
