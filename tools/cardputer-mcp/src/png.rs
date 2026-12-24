//! RGB565 framebuffer to PNG, upscaled, without external crates. The deflate is
//! fixed-Huffman with matches only against the previous byte, pixel and row,
//! which is all an upscaled UI screenshot needs.

pub fn from_rgb565(fb: &[u8], w: usize, h: usize, stride: usize, scale: usize) -> Vec<u8> {
    let row_len = 1 + w * scale * 3;
    let mut raw = Vec::with_capacity(row_len * h * scale);
    for y in 0..h {
        let mut row = Vec::with_capacity(row_len);
        row.push(0); // filter: none
        for x in 0..w {
            let o = y * stride + x * 2;
            let v = u16::from_le_bytes([fb[o], fb[o + 1]]) as u32;
            let px = [
                ((v >> 11) * 255 / 31) as u8,
                (((v >> 5) & 63) * 255 / 63) as u8,
                ((v & 31) * 255 / 31) as u8,
            ];
            for _ in 0..scale {
                row.extend_from_slice(&px);
            }
        }
        for _ in 0..scale {
            raw.extend_from_slice(&row);
        }
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&((w * scale) as u32).to_be_bytes());
    ihdr.extend_from_slice(&((h * scale) as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib(&raw, row_len));
    chunk(&mut out, b"IEND", &[]);
    out
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut c = !0u32;
    for &b in &out[start..] {
        c ^= b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg());
        }
    }
    out.extend_from_slice(&(!c).to_be_bytes());
}

struct Bits {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u32, len: u32) {
        self.acc |= value << self.n;
        self.n += len;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// Huffman codes go in most significant bit first.
    fn huff(&mut self, code: u32, len: u32) {
        self.put(code.reverse_bits() >> (32 - len), len);
    }
    fn symbol(&mut self, s: u32) {
        match s {
            0..=143 => self.huff(0x30 + s, 8),
            144..=255 => self.huff(0x190 + s - 144, 9),
            256..=279 => self.huff(s - 256, 7),
            _ => self.huff(0xC0 + s - 280, 8),
        }
    }
}

const LEN_BASE: [usize; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
    131, 163, 195, 227, 258,
];
const DIST_BASE: [usize; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];

fn zlib(data: &[u8], row_len: usize) -> Vec<u8> {
    let mut b = Bits { out: vec![0x78, 0x01], acc: 0, n: 0 };
    b.put(1, 1); // final block
    b.put(1, 2); // fixed Huffman
    let mut i = 0;
    while i < data.len() {
        let (mut best, mut dist) = (0, 0);
        for d in [1, 3, row_len] {
            if d > i || d > 32768 {
                continue;
            }
            let mut n = 0;
            while n < 258 && i + n < data.len() && data[i + n] == data[i + n - d] {
                n += 1;
            }
            if n > best {
                (best, dist) = (n, d);
            }
        }
        if best < 3 {
            b.symbol(data[i] as u32);
            i += 1;
            continue;
        }
        let l = LEN_BASE.iter().rposition(|&x| x <= best).unwrap();
        b.symbol(257 + l as u32);
        let extra = if l < 8 || l == 28 { 0 } else { l as u32 / 4 - 1 };
        b.put((best - LEN_BASE[l]) as u32, extra);
        let d = DIST_BASE.iter().rposition(|&x| x <= dist).unwrap();
        b.huff(d as u32, 5);
        let extra = if d < 4 { 0 } else { d as u32 / 2 - 1 };
        b.put((dist - DIST_BASE[d]) as u32, extra);
        i += best;
    }
    b.symbol(256);
    b.put(0, 7); // flush
    let (mut a, mut s) = (1u32, 0u32);
    for &x in data {
        a = (a + x as u32) % 65521;
        s = (s + a) % 65521;
    }
    b.out.extend_from_slice(&((s << 16) | a).to_be_bytes());
    b.out
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}
