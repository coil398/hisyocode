fn rgb(r: u16, g: u16, b: u16) -> u32 {
    u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
}

pub(super) fn palette(index: u16) -> u32 {
    const COLORS: [u32; 16] = [
        0x151515, 0xe45555, 0x65bd62, 0xd2b450, 0x689bea, 0xbd78e3, 0x59bec9, 0xd4d4d4, 0x777777,
        0xff7070, 0x8bdf7a, 0xffdf80, 0x83b4ff, 0xdf9cff, 0x7ce3e8, 0xffffff,
    ];
    match index {
        0..=15 => COLORS[usize::from(index)],
        16..=231 => {
            let n = index - 16;
            let level = |v| if v == 0 { 0 } else { 55 + 40 * v };
            rgb(level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        _ => {
            let v = 8 + (index - 232) * 10;
            rgb(v, v, v)
        }
    }
}
