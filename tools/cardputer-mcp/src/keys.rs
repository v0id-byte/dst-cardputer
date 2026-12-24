//! The Cardputer Zero keyboard as the TCA8418 driver reports it, and the
//! `input_event` stream that imitates it.
//!
//! Source: the device tree (`linux,keymap`, `linux,keymap1` = sym layer,
//! `linux,keymap2` = fn layer) and the launcher's
//! `tca8418_keypad_m5stack_keymap.map`, which names the symbol codes. The
//! driver does the layer switching itself and emits the translated code, so we
//! emit the translated code too, with the fn/sym key held around it.

const SHIFT: u16 = 42;
const CTRL: u16 = 29;
const ALT: u16 = 56;
const FN: u16 = 389;
const SYM: u16 = 383;
const DELETE: u16 = 111;
const SYSRQ: u16 = 99;

/// Printable keys without a layer: (char, code).
const BASE: &[(char, u16)] = &[
    ('1', 2), ('2', 3), ('3', 4), ('4', 5), ('5', 6), ('6', 7), ('7', 8), ('8', 9), ('9', 10),
    ('0', 11), ('q', 16), ('w', 17), ('e', 18), ('r', 19), ('t', 20), ('y', 21), ('u', 22),
    ('i', 23), ('o', 24), ('p', 25), ('a', 30), ('s', 31), ('d', 32), ('f', 33), ('g', 34),
    ('h', 35), ('j', 36), ('k', 37), ('l', 38), ('z', 44), ('x', 45), ('c', 46), ('v', 47),
    ('b', 48), ('n', 49), ('m', 50), (' ', 57),
];

/// Sym layer: (symbol, code, physical key it is printed on).
const SYM_LAYER: &[(char, u16, char)] = &[
    ('!', 26, '1'), ('@', 27, '2'), ('#', 39, '3'), ('$', 40, '4'), ('%', 41, '5'),
    ('^', 43, '6'), ('&', 51, '7'), ('*', 52, '8'), ('(', 53, '9'), (')', 94, '0'),
    ('~', 55, 'q'), ('`', 69, 'w'), ('_', 70, 'e'), ('-', 71, 'r'), ('+', 72, 't'),
    ('=', 73, 'y'), ('[', 74, 'u'), (']', 75, 'i'), ('{', 76, 'o'), ('}', 77, 'p'),
    (';', 79, 'a'), (':', 80, 's'), ('\'', 81, 'd'), ('"', 82, 'g'), ('<', 83, 'h'),
    ('>', 85, 'j'), ('\\', 86, 'k'), ('|', 89, 'l'), (',', 90, 'v'), ('.', 91, 'b'),
    ('/', 92, 'n'), ('?', 93, 'm'),
];

/// Fn layer: (name, code, physical key it is printed on).
const FN_LAYER: &[(&str, u16, &str)] = &[
    ("f1", 59, "1"), ("f2", 60, "2"), ("f3", 61, "3"), ("f4", 62, "4"), ("f5", 63, "5"),
    ("f6", 64, "6"), ("f7", 65, "7"), ("f8", 66, "8"), ("f9", 67, "9"), ("f10", 68, "0"),
    ("f11", 87, "o"), ("f12", 88, "p"), ("delete", DELETE, "backspace"),
    ("playpause", 164, "q"), ("previoussong", 165, "w"), ("nextsong", 163, "e"),
    ("brightnessdown", 224, "u"), ("brightnessup", 225, "i"), ("mute", 113, "a"),
    ("volumedown", 114, "s"), ("volumeup", 115, "d"), ("up", 103, "f"), ("help", 138, "h"),
    ("sysrq", SYSRQ, "j"), ("home", 102, "k"), ("pageup", 104, "l"), ("left", 105, "z"),
    ("down", 108, "x"), ("right", 106, "c"), ("insert", 110, "b"), ("end", 107, "n"),
    ("pagedown", 109, "m"),
];

/// Keys held down together, then the key itself.
#[derive(Debug, PartialEq)]
pub struct Stroke {
    pub mods: Vec<u16>,
    pub key: u16,
}

fn char_stroke(c: char) -> Option<Stroke> {
    let c = match c {
        '\n' => return Some(Stroke { mods: vec![], key: 28 }),
        '\t' => return Some(Stroke { mods: vec![], key: 15 }),
        c => c,
    };
    if let Some(&(_, key)) = BASE.iter().find(|(b, _)| *b == c) {
        return Some(Stroke { mods: vec![], key });
    }
    if c.is_ascii_uppercase() {
        let lower = c.to_ascii_lowercase();
        let &(_, key) = BASE.iter().find(|(b, _)| *b == lower)?;
        return Some(Stroke { mods: vec![SHIFT], key });
    }
    SYM_LAYER
        .iter()
        .find(|s| s.0 == c)
        .map(|s| Stroke { mods: vec![SYM], key: s.1 })
}

pub fn text_strokes(text: &str) -> Result<Vec<Stroke>, String> {
    text.chars()
        .filter(|&c| c != '\r')
        .map(|c| {
            char_stroke(c).ok_or_else(|| {
                format!("the keyboard has no key for {c:?} (ASCII only; type pinyin for Chinese)")
            })
        })
        .collect()
}

/// `"ctrl+space"`, `"fn+z"` (= left), `"pageup"`, `"sym+q"` (= `~`), `"A"`, `"+"`.
pub fn parse_combo(combo: &str) -> Result<Stroke, String> {
    let (head, name) = if combo == "+" {
        ("", "+")
    } else if let Some(head) = combo.strip_suffix("++") {
        (head, "+")
    } else {
        combo.rsplit_once('+').unwrap_or(("", combo))
    };
    let (mut mods, mut layer_fn, mut layer_sym) = (Vec::new(), false, false);
    for m in head.split('+').filter(|m| !m.is_empty()) {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.push(CTRL),
            "shift" | "aa" => mods.push(SHIFT),
            "alt" => mods.push(ALT),
            "fn" => layer_fn = true,
            "sym" => layer_sym = true,
            other => return Err(format!("unknown modifier {other:?} in {combo:?}")),
        }
    }
    let lower = name.to_ascii_lowercase();
    let named = match lower.as_str() {
        "esc" | "escape" => Some(1),
        "tab" => Some(15),
        "enter" | "return" => Some(28),
        "space" => Some(57),
        "backspace" => Some(14),
        "shift" | "aa" => Some(SHIFT),
        "ctrl" | "control" => Some(CTRL),
        "alt" => Some(ALT),
        "fn" => Some(FN),
        "sym" => Some(SYM),
        _ => None,
    };
    let alias = match lower.as_str() {
        "pgup" => "pageup",
        "pgdn" | "pgdown" => "pagedown",
        "del" => "delete",
        "ins" => "insert",
        other => other,
    };
    let key = if layer_fn {
        // fn + the physical key it is printed on, or fn + the result's name.
        mods.push(FN);
        match FN_LAYER.iter().find(|f| f.2 == lower || f.0 == alias) {
            Some(f) => f.1,
            // Keys the fn layer leaves alone.
            None => named
                .or_else(|| match name.chars().next() {
                    Some(c) if name.len() == 1 => BASE.iter().find(|b| b.0 == c).map(|b| b.1),
                    _ => None,
                })
                .ok_or_else(|| format!("fn has no key {name:?}"))?,
        }
    } else if layer_sym {
        mods.push(SYM);
        let c = name.chars().next().filter(|_| name.chars().count() == 1);
        match c.and_then(|c| SYM_LAYER.iter().find(|s| s.2 == c || s.0 == c)) {
            Some(s) => s.1,
            None => named.ok_or_else(|| format!("sym has no key {name:?}"))?,
        }
    } else if let Some(k) = named {
        k
    } else if let Some(f) = FN_LAYER.iter().find(|f| f.0 == alias) {
        mods.push(FN);
        f.1
    } else {
        let mut chars = name.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return Err(format!("unknown key {name:?} in {combo:?}"));
        };
        let s = char_stroke(c).ok_or_else(|| format!("unknown key {name:?}"))?;
        mods.extend(s.mods);
        s.key
    };
    // The kernel's console handler also receives these events: Ctrl+Alt+Del
    // reboots and Alt+SysRq is magic SysRq (reboot, crash, ...).
    if mods.contains(&ALT) && (key == SYSRQ || (key == DELETE && mods.contains(&CTRL))) {
        return Err(format!("{combo:?} is refused: it can reboot or crash the device"));
    }
    Ok(Stroke { mods, key })
}

/// One `EV_KEY` + `SYN_REPORT` as a `printf` octal string (aarch64 layout:
/// two i64 timestamps, u16 type, u16 code, i32 value).
fn event(code: u16, down: bool) -> String {
    let mut b = Vec::with_capacity(48);
    for (kind, code, value) in [(1u16, code, down as i32), (0, 0, 0)] {
        b.extend_from_slice(&[0; 16]);
        b.extend_from_slice(&kind.to_le_bytes());
        b.extend_from_slice(&code.to_le_bytes());
        b.extend_from_slice(&value.to_le_bytes());
    }
    b.iter().map(|x| format!("\\{x:03o}")).collect()
}

/// A device-side `sh` script that plays the strokes. It runs entirely on the
/// device and releases every key on exit, so a dropped USB link cannot leave a
/// key stuck down.
pub fn script(dev: &str, strokes: &[Stroke], hold_ms: u64, gap_ms: u64) -> String {
    let mut used: Vec<u16> = strokes
        .iter()
        .flat_map(|s| s.mods.iter().copied().chain([s.key]))
        .collect();
    used.sort_unstable();
    used.dedup();
    let release: String = used.iter().map(|&k| event(k, false)).collect();
    let sleep = |ms: u64| format!("sleep {}.{:03}\n", ms / 1000, ms % 1000);
    let send = |k: u16, down: bool| format!("printf '{}' >&3\n", event(k, down));
    let mut s = format!(
        "exec 3>{dev} || exit 1\ntrap \"printf '{release}' >&3\" EXIT\ntrap 'exit 1' HUP INT TERM\n"
    );
    for st in strokes {
        for &m in &st.mods {
            s += &send(m, true);
        }
        s += &send(st.key, true);
        s += &sleep(hold_ms);
        s += &send(st.key, false);
        for &m in st.mods.iter().rev() {
            s += &send(m, false);
        }
        s += &sleep(gap_ms);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(mods: &[u16], key: u16) -> Stroke {
        Stroke { mods: mods.to_vec(), key }
    }

    #[test]
    fn combos() {
        assert_eq!(parse_combo("ctrl+space").unwrap(), st(&[CTRL], 57));
        assert_eq!(parse_combo("fn+z").unwrap(), st(&[FN], 105));
        assert_eq!(parse_combo("left").unwrap(), st(&[FN], 105));
        assert_eq!(parse_combo("PgDn").unwrap(), st(&[FN], 109));
        assert_eq!(parse_combo("sym+q").unwrap(), st(&[SYM], 55));
        assert_eq!(parse_combo("+").unwrap(), st(&[SYM], 72));
        assert_eq!(parse_combo("ctrl++").unwrap(), st(&[CTRL, SYM], 72));
        assert_eq!(parse_combo("shift+tab").unwrap(), st(&[SHIFT], 15));
        assert_eq!(parse_combo("A").unwrap(), st(&[SHIFT], 30));
        assert!(parse_combo("hyper+a").is_err());
        assert!(parse_combo("nope").is_err());
    }

    #[test]
    fn reboot_combos_are_refused() {
        for c in ["ctrl+alt+delete", "ctrl+alt+fn+backspace", "alt+fn+j", "alt+sysrq"] {
            assert!(parse_combo(c).unwrap_err().contains("refused"), "{c}");
        }
    }

    #[test]
    fn all_printable_ascii_is_typable() {
        let all: String = (' '..='~').collect();
        assert_eq!(text_strokes(&all).unwrap().len(), 95);
        assert!(text_strokes("中").is_err());
    }

    #[test]
    fn script_releases_on_exit() {
        let s = script("/dev/x", &[st(&[CTRL], 57)], 3500, 20);
        assert!(s.contains("trap \"printf") && s.contains("sleep 3.500"));
        // press: two events of 24 bytes, 4 chars per byte
        assert_eq!(event(57, true).len(), 48 * 4);
    }
}
