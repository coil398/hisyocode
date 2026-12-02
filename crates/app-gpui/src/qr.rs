//! バイトモードの QR。公式の共有 URL を画面に出すために使う。

/// 誤り訂正レベル。M を優先し、収まらなければ L。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EcLevel {
    L,
    M,
}

/// モジュール行列。`size` は一辺。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Qr {
    pub size: usize,
    modules: Vec<bool>,
}

impl Qr {
    pub fn module(&self, row: usize, col: usize) -> bool {
        self.modules[row * self.size + col]
    }
}

/// `data` を QR にする。長すぎるときは誤り。
pub fn encode(data: &str) -> Result<Qr, String> {
    encode_bytes(data.as_bytes())
}

pub fn encode_bytes(data: &[u8]) -> Result<Qr, String> {
    for version in 1..=10 {
        for &level in &[EcLevel::M, EcLevel::L] {
            if data.len() <= byte_capacity(version, level) {
                return Ok(encode_version(data, version, level));
            }
        }
    }
    Err("QR に収まりません".into())
}

fn byte_capacity(version: usize, level: EcLevel) -> usize {
    BYTE_CAP[level_index(level)][version]
}

fn level_index(level: EcLevel) -> usize {
    match level {
        EcLevel::L => 0,
        EcLevel::M => 1,
    }
}

fn ecl_bits(level: EcLevel) -> u8 {
    match level {
        EcLevel::L => 0b01,
        EcLevel::M => 0b00,
    }
}

/// バイト容量（モード・桁数・終端を除いた実データ）。添字はバージョン。
const BYTE_CAP: [[usize; 11]; 2] = [
    // L
    [0, 17, 32, 53, 78, 106, 134, 154, 192, 230, 271],
    // M
    [0, 14, 26, 42, 62, 84, 106, 122, 152, 180, 213],
];

/// (ec_per_block, group1_blocks, group1_data, group2_blocks, group2_data)
const BLOCKS: [[[u8; 5]; 11]; 2] = [
    // L
    [
        [0, 0, 0, 0, 0],
        [7, 1, 19, 0, 0],
        [10, 1, 34, 0, 0],
        [15, 1, 55, 0, 0],
        [20, 1, 80, 0, 0],
        [26, 1, 108, 0, 0],
        [18, 2, 68, 0, 0],
        [20, 2, 78, 0, 0],
        [24, 2, 97, 0, 0],
        [30, 2, 116, 0, 0],
        [18, 2, 68, 2, 69],
    ],
    // M
    [
        [0, 0, 0, 0, 0],
        [10, 1, 16, 0, 0],
        [16, 1, 28, 0, 0],
        [26, 1, 44, 0, 0],
        [18, 2, 32, 0, 0],
        [24, 2, 43, 0, 0],
        [16, 4, 27, 0, 0],
        [18, 4, 31, 0, 0],
        [22, 2, 38, 2, 39],
        [22, 3, 36, 2, 37],
        [26, 4, 43, 1, 44],
    ],
];

const ALIGN: [&[u8]; 11] = [
    &[],
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
];

/// バージョン情報（v7–10）。ISO/IEC 18004。
const VERSION_BITS: [u32; 11] = [
    0, 0, 0, 0, 0, 0, 0, 0x07C94, 0x085BC, 0x09A99, 0x0A4D3,
];

fn encode_version(data: &[u8], version: usize, level: EcLevel) -> Qr {
    let codewords = data_codewords(data, version, level);
    let ecced = interleave(codewords, version, level);
    let size = 21 + 4 * (version - 1);
    let mut reserved = vec![false; size * size];
    let mut modules = vec![false; size * size];
    place_function(size, version, &mut modules, &mut reserved);
    place_data(size, &ecced, &reserved, &mut modules);
    let (best_mask, masked) = best_mask(size, version, level, &modules, &reserved);
    let mut final_modules = masked;
    place_format(size, level, best_mask, &mut final_modules);
    if version >= 7 {
        place_version(size, version, &mut final_modules);
    }
    Qr {
        size,
        modules: final_modules,
    }
}

fn data_codewords(data: &[u8], version: usize, level: EcLevel) -> Vec<u8> {
    let total = data_total(version, level);
    let cc_bits = if version <= 9 { 8 } else { 16 };
    let mut bits = BitBuf::new();
    bits.push(0b0100, 4);
    bits.push(data.len() as u32, cc_bits);
    for &b in data {
        bits.push(u32::from(b), 8);
    }
    let limit = total * 8;
    let remain = limit.saturating_sub(bits.len());
    bits.push(0, remain.min(4));
    while bits.len() % 8 != 0 && bits.len() < limit {
        bits.push(0, 1);
    }
    let pads = [0xEC, 0x11];
    let mut pad = 0;
    while bits.len() / 8 < total {
        bits.push(pads[pad % 2], 8);
        pad += 1;
    }
    bits.into_bytes()
}

fn data_total(version: usize, level: EcLevel) -> usize {
    let [_, n1, c1, n2, c2] = BLOCKS[level_index(level)][version];
    usize::from(n1) * usize::from(c1) + usize::from(n2) * usize::from(c2)
}

fn interleave(data: Vec<u8>, version: usize, level: EcLevel) -> Vec<u8> {
    let [ec, n1, c1, n2, c2] = BLOCKS[level_index(level)][version].map(usize::from);
    let mut blocks = Vec::new();
    let mut offset = 0;
    for _ in 0..n1 {
        let slice = &data[offset..offset + c1];
        let ecc = reed_solomon(slice, ec);
        blocks.push((slice.to_vec(), ecc));
        offset += c1;
    }
    for _ in 0..n2 {
        let slice = &data[offset..offset + c2];
        let ecc = reed_solomon(slice, ec);
        blocks.push((slice.to_vec(), ecc));
        offset += c2;
    }
    let mut out = Vec::new();
    let max_data = blocks.iter().map(|(d, _)| d.len()).max().unwrap_or(0);
    for i in 0..max_data {
        for (d, _) in &blocks {
            if i < d.len() {
                out.push(d[i]);
            }
        }
    }
    for i in 0..ec {
        for (_, e) in &blocks {
            out.push(e[i]);
        }
    }
    out
}

fn reed_solomon(data: &[u8], ec: usize) -> Vec<u8> {
    let gen = generator(ec);
    let mut ecc = vec![0u8; ec];
    for &b in data {
        let factor = b ^ ecc[0];
        ecc.copy_within(1.., 0);
        ecc[ec - 1] = 0;
        if factor == 0 {
            continue;
        }
        for i in 0..ec {
            ecc[i] ^= gf_mul(gen[i], factor);
        }
    }
    ecc
}

fn generator(ec: usize) -> Vec<u8> {
    // 係数は高い次数から。x^ec + … + 1 の後ろ ec 個（先頭 1 は省略）。
    let mut poly = vec![1u8];
    for i in 0..ec {
        let mut next = vec![0u8; poly.len() + 1];
        let a = GF_EXP[i % 255];
        for (j, &c) in poly.iter().enumerate() {
            next[j] ^= c;
            next[j + 1] ^= gf_mul(c, a);
        }
        poly = next;
    }
    poly[1..].to_vec()
}

fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        GF_EXP[(usize::from(GF_LOG[a as usize]) + usize::from(GF_LOG[b as usize])) % 255]
    }
}

const GF_EXP: [u8; 512] = {
    let mut exp = [0u8; 512];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    exp
};

const GF_LOG: [u8; 256] = {
    let mut log = [0u8; 256];
    let mut i = 0;
    while i < 255 {
        log[GF_EXP[i] as usize] = i as u8;
        i += 1;
    }
    log
};

struct BitBuf {
    bits: Vec<bool>,
}

impl BitBuf {
    fn new() -> Self {
        Self { bits: Vec::new() }
    }

    fn push(&mut self, value: u32, width: usize) {
        for i in (0..width).rev() {
            self.bits.push((value >> i) & 1 == 1);
        }
    }

    fn len(&self) -> usize {
        self.bits.len()
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = vec![0u8; self.bits.len().div_ceil(8)];
        for (i, bit) in self.bits.into_iter().enumerate() {
            if bit {
                out[i / 8] |= 1 << (7 - (i % 8));
            }
        }
        out
    }
}

fn idx(size: usize, row: usize, col: usize) -> usize {
    row * size + col
}

fn place_function(size: usize, version: usize, modules: &mut [bool], reserved: &mut [bool]) {
    let finders = [(0usize, 0usize), (0, size - 7), (size - 7, 0)];
    for &(r0, c0) in &finders {
        place_finder(size, r0, c0, modules, reserved);
        place_separator(size, r0, c0, reserved);
    }
    for &r in ALIGN[version] {
        for &c in ALIGN[version] {
            let r = usize::from(r);
            let c = usize::from(c);
            if overlaps_finder(size, r, c) {
                continue;
            }
            place_alignment(size, r, c, modules, reserved);
        }
    }
    for i in 8..size - 8 {
        let dark = i % 2 == 0;
        set(size, 6, i, dark, true, modules, reserved);
        set(size, i, 6, dark, true, modules, reserved);
    }
    // 暗モジュール
    let dark_r = 4 * version + 9;
    set(size, dark_r, 8, true, true, modules, reserved);
    reserve_format(size, reserved);
    if version >= 7 {
        reserve_version(size, reserved);
    }
}

fn overlaps_finder(size: usize, center: usize, other: usize) -> bool {
    let r = center;
    let c = other;
    // 中心がファインダと重なる
    let in_finder = |row: usize, col: usize| {
        (row <= 8 && col <= 8)
            || (row <= 8 && col + 8 >= size)
            || (row + 8 >= size && col <= 8)
    };
    // alignment は 5x5、中心から ±2
    for dr in 0..5 {
        for dc in 0..5 {
            let row = r + dr - 2;
            let col = c + dc - 2;
            if in_finder(row, col) {
                return true;
            }
        }
    }
    false
}

fn place_finder(
    size: usize,
    r0: usize,
    c0: usize,
    modules: &mut [bool],
    reserved: &mut [bool],
) {
    for r in 0..7 {
        for c in 0..7 {
            let on_edge = r == 0 || r == 6 || c == 0 || c == 6;
            let in_core = (2..5).contains(&r) && (2..5).contains(&c);
            set(size, r0 + r, c0 + c, on_edge || in_core, true, modules, reserved);
        }
    }
}

fn place_separator(size: usize, r0: usize, c0: usize, reserved: &mut [bool]) {
    for i in 0..=8 {
        // 横
        if let Some(r) = checked_sep_row(r0, -1, size) {
            if let Some(c) = checked_sep_col_h(c0, i as isize, size) {
                reserved[idx(size, r, c)] = true;
            }
        }
        if let Some(r) = checked_sep_row(r0, 7, size) {
            if let Some(c) = checked_sep_col_h(c0, i as isize, size) {
                reserved[idx(size, r, c)] = true;
            }
        }
        // 縦
        if let Some(c) = checked_sep_col(c0, -1, size) {
            if let Some(r) = checked_sep_row_v(r0, i as isize, size) {
                reserved[idx(size, r, c)] = true;
            }
        }
        if let Some(c) = checked_sep_col(c0, 7, size) {
            if let Some(r) = checked_sep_row_v(r0, i as isize, size) {
                reserved[idx(size, r, c)] = true;
            }
        }
    }
}

fn checked_sep_row(r0: usize, d: isize, size: usize) -> Option<usize> {
    let r = r0 as isize + d;
    (r >= 0 && r < size as isize).then_some(r as usize)
}

fn checked_sep_col(c0: usize, d: isize, size: usize) -> Option<usize> {
    let c = c0 as isize + d;
    (c >= 0 && c < size as isize).then_some(c as usize)
}

fn checked_sep_col_h(c0: usize, i: isize, size: usize) -> Option<usize> {
    let c = c0 as isize + i - 1;
    (c >= 0 && c < size as isize).then_some(c as usize)
}

fn checked_sep_row_v(r0: usize, i: isize, size: usize) -> Option<usize> {
    let r = r0 as isize + i - 1;
    (r >= 0 && r < size as isize).then_some(r as usize)
}

fn place_alignment(
    size: usize,
    center_r: usize,
    center_c: usize,
    modules: &mut [bool],
    reserved: &mut [bool],
) {
    for dr in -2isize..=2 {
        for dc in -2isize..=2 {
            let on = dr.abs() == 2 || dc.abs() == 2 || (dr == 0 && dc == 0);
            let r = (center_r as isize + dr) as usize;
            let c = (center_c as isize + dc) as usize;
            set(size, r, c, on, true, modules, reserved);
        }
    }
}

fn reserve_format(size: usize, reserved: &mut [bool]) {
    for i in 0..9 {
        if i != 6 {
            reserved[idx(size, 8, i)] = true;
            reserved[idx(size, i, 8)] = true;
        }
    }
    for i in 0..8 {
        reserved[idx(size, 8, size - 1 - i)] = true;
        reserved[idx(size, size - 1 - i, 8)] = true;
    }
}

fn reserve_version(size: usize, reserved: &mut [bool]) {
    for i in 0..6 {
        for j in 0..3 {
            reserved[idx(size, i, size - 11 + j)] = true;
            reserved[idx(size, size - 11 + j, i)] = true;
        }
    }
}

fn set(
    size: usize,
    row: usize,
    col: usize,
    dark: bool,
    reserve: bool,
    modules: &mut [bool],
    reserved: &mut [bool],
) {
    let i = idx(size, row, col);
    modules[i] = dark;
    if reserve {
        reserved[i] = true;
    }
}

fn place_data(size: usize, data: &[u8], reserved: &[bool], modules: &mut [bool]) {
    let mut bit = 0;
    let total_bits = data.len() * 8;
    let mut col = size as isize - 1;
    let mut upward = true;
    while col > 0 {
        if col == 6 {
            col -= 1;
        }
        let rows: Box<dyn Iterator<Item = usize>> = if upward {
            Box::new((0..size).rev())
        } else {
            Box::new(0..size)
        };
        for row in rows {
            for dc in [0, -1] {
                let c = (col + dc) as usize;
                if reserved[idx(size, row, c)] {
                    continue;
                }
                let dark = if bit < total_bits {
                    let byte = data[bit / 8];
                    (byte >> (7 - (bit % 8))) & 1 == 1
                } else {
                    false
                };
                modules[idx(size, row, c)] = dark;
                bit += 1;
            }
        }
        upward = !upward;
        col -= 2;
    }
}

fn mask_bit(mask: u8, row: usize, col: usize) -> bool {
    let r = row;
    let c = col;
    match mask {
        0 => (r + c) % 2 == 0,
        1 => r % 2 == 0,
        2 => c % 3 == 0,
        3 => (r + c) % 3 == 0,
        4 => (r / 2 + c / 3) % 2 == 0,
        5 => (r * c) % 2 + (r * c) % 3 == 0,
        6 => ((r * c) % 2 + (r * c) % 3) % 2 == 0,
        7 => ((r + c) % 2 + (r * c) % 3) % 2 == 0,
        _ => false,
    }
}

fn best_mask(
    size: usize,
    version: usize,
    level: EcLevel,
    modules: &[bool],
    reserved: &[bool],
) -> (u8, Vec<bool>) {
    let mut best_score = i32::MAX;
    let mut best_mask = 0;
    for mask in 0..8 {
        let mut cand = modules.to_vec();
        for r in 0..size {
            for c in 0..size {
                if !reserved[idx(size, r, c)] && mask_bit(mask, r, c) {
                    cand[idx(size, r, c)] = !cand[idx(size, r, c)];
                }
            }
        }
        place_format(size, level, mask, &mut cand);
        if version >= 7 {
            place_version(size, version, &mut cand);
        }
        let score = penalty(&cand, size);
        if score < best_score {
            best_score = score;
            best_mask = mask;
        }
    }
    // format/version は呼び出し側でもう一度書く。マスク済みデータだけ返す。
    let mut data_only = modules.to_vec();
    for r in 0..size {
        for c in 0..size {
            if !reserved[idx(size, r, c)] && mask_bit(best_mask, r, c) {
                data_only[idx(size, r, c)] = !data_only[idx(size, r, c)];
            }
        }
    }
    (best_mask, data_only)
}

fn format_bits(level: EcLevel, mask: u8) -> u16 {
    let data = (u16::from(ecl_bits(level)) << 3) | u16::from(mask);
    let mut rem = data << 10;
    for i in (0..=4).rev() {
        if rem & (1 << (i + 10)) != 0 {
            rem ^= 0x537 << i;
        }
    }
    ((data << 10) | (rem & 0x3FF)) ^ 0x5412
}

fn place_format(size: usize, level: EcLevel, mask: u8, modules: &mut [bool]) {
    let bits = format_bits(level, mask);
    // 位置: 時計回りに仕様どおり
    // 横: (8,0..5) skip 6, (8,7), (8,8) と (8, size-8..size-1)
    // 実際の配置順序は MSB first
    let mut coords_a = Vec::new();
    for c in 0..6 {
        coords_a.push((8, c));
    }
    coords_a.push((8, 7));
    coords_a.push((8, 8));
    coords_a.push((7, 8));
    for r in (0..6).rev() {
        coords_a.push((r, 8));
    }
    let mut coords_b = Vec::new();
    for r in (size - 7..size).rev() {
        coords_b.push((r, 8));
    }
    for c in size - 8..size {
        coords_b.push((8, c));
    }
    for i in 0..15 {
        let dark = (bits >> (14 - i)) & 1 == 1;
        let (r, c) = coords_a[i];
        modules[idx(size, r, c)] = dark;
        let (r, c) = coords_b[i];
        modules[idx(size, r, c)] = dark;
    }
}

fn place_version(size: usize, version: usize, modules: &mut [bool]) {
    let bits = VERSION_BITS[version];
    for i in 0..18 {
        let dark = (bits >> i) & 1 == 1;
        let a = i / 3;
        let b = i % 3;
        modules[idx(size, a, size - 11 + b)] = dark;
        modules[idx(size, size - 11 + b, a)] = dark;
    }
}

fn penalty(modules: &[bool], size: usize) -> i32 {
    let mut score = 0;
    // N1: 5 以上の同色連続
    for r in 0..size {
        score += run_penalty(modules, size, r, true);
        score += run_penalty(modules, size, r, false);
    }
    // N2: 2x2 同色
    for r in 0..size - 1 {
        for c in 0..size - 1 {
            let a = modules[idx(size, r, c)];
            if a == modules[idx(size, r, c + 1)]
                && a == modules[idx(size, r + 1, c)]
                && a == modules[idx(size, r + 1, c + 1)]
            {
                score += 3;
            }
        }
    }
    // N3: finder-like 1:1:3:1:1 plus 4 white
    for r in 0..size {
        score += pattern_penalty(modules, size, r, true);
        score += pattern_penalty(modules, size, r, false);
    }
    // N4: dark ratio
    let dark = modules.iter().filter(|m| **m).count();
    let percent = dark * 100 / (size * size);
    let k = (percent as i32 - 50).unsigned_abs() as i32 / 5;
    score += k * 10;
    score
}

fn run_penalty(modules: &[bool], size: usize, line: usize, horizontal: bool) -> i32 {
    let mut score = 0;
    let mut run = 1;
    let mut prev = at(modules, size, line, 0, horizontal);
    for i in 1..size {
        let cur = at(modules, size, line, i, horizontal);
        if cur == prev {
            run += 1;
        } else {
            if run >= 5 {
                score += 3 + (run - 5);
            }
            run = 1;
            prev = cur;
        }
    }
    if run >= 5 {
        score += 3 + (run - 5);
    }
    score
}

fn pattern_penalty(modules: &[bool], size: usize, line: usize, horizontal: bool) -> i32 {
    let mut score = 0;
    if size < 11 {
        return 0;
    }
    let pat1 = [true, false, true, true, true, false, true, false, false, false, false];
    let pat2 = [false, false, false, false, true, false, true, true, true, false, true];
    for start in 0..=size - 11 {
        let mut m1 = true;
        let mut m2 = true;
        for i in 0..11 {
            let v = at(modules, size, line, start + i, horizontal);
            if v != pat1[i] {
                m1 = false;
            }
            if v != pat2[i] {
                m2 = false;
            }
        }
        if m1 || m2 {
            score += 40;
        }
    }
    score
}

fn at(modules: &[bool], size: usize, line: usize, i: usize, horizontal: bool) -> bool {
    if horizontal {
        modules[idx(size, line, i)]
    } else {
        modules[idx(size, i, line)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finder_ok(qr: &Qr, r0: usize, c0: usize) {
        for r in 0..7 {
            for c in 0..7 {
                let on_edge = r == 0 || r == 6 || c == 0 || c == 6;
                let in_core = (2..5).contains(&r) && (2..5).contains(&c);
                assert_eq!(
                    qr.module(r0 + r, c0 + c),
                    on_edge || in_core,
                    "finder {r0},{c0} at {r},{c}"
                );
            }
        }
    }

    #[test]
    fn encode_has_finders_and_is_stable() {
        let qr = encode("http://127.0.0.1:17475/#k=example").expect("qr");
        assert!(qr.size >= 21);
        assert_eq!(qr.size % 4, 1);
        finder_ok(&qr, 0, 0);
        finder_ok(&qr, 0, qr.size - 7);
        finder_ok(&qr, qr.size - 7, 0);
        let again = encode("http://127.0.0.1:17475/#k=example").expect("qr");
        assert_eq!(qr, again);
    }

    #[test]
    fn finder_separator_corners_are_reserved_before_placing_data() {
        let size = 33;
        let mut modules = vec![false; size * size];
        let mut reserved = vec![false; size * size];
        place_function(size, 4, &mut modules, &mut reserved);
        for (row, col) in [(7, 7), (7, size - 8), (size - 8, 7)] {
            assert!(reserved[idx(size, row, col)]);
            assert!(!modules[idx(size, row, col)]);
        }
    }

    #[test]
    fn short_text_uses_version_one_or_two() {
        let qr = encode("HELLO").expect("qr");
        assert!(qr.size == 21 || qr.size == 25);
        finder_ok(&qr, 0, 0);
    }

    #[test]
    fn long_urls_use_the_standard_version_bits() {
        for (length, version, version_bits) in [(174, 8, 0x085BC), (200, 9, 0x09A99), (265, 10, 0x0A4D3)] {
            let url = format!("https://{}", "a".repeat(length - 8));
            let qr = encode(&url).unwrap();
            assert_eq!(qr.size, 17 + version * 4);
            let bits = (0..18).fold(0, |bits, i| {
                bits | (u32::from(qr.module(i / 3, qr.size - 11 + i % 3)) << i)
            });
            assert_eq!(bits, version_bits);
        }
    }

    #[test]
    fn too_long_is_error() {
        let data = vec![b'a'; 300];
        assert!(encode_bytes(&data).is_err());
    }

    #[test]
    fn format_mask_zero_medium_matches_spec() {
        // ECL M (00) mask 0 → data nibble 0, xor 0x5412
        let bits = format_bits(EcLevel::M, 0);
        assert_eq!(bits, 0x5412);
    }
}
