//! The kitty graphics protocol, as far as gaviero speaks it: the escape
//! sequences that send and delete pictures, and the cells that show them.
//!
//! A picture is sent to the terminal once, as PNG data inside `ESC _G … ESC \`
//! commands, with a *virtual* placement (`U=1`): nothing appears yet. It is
//! then shown by ordinary cells holding [`PLACEHOLDER`] plus one diacritic for
//! the row and one for the column of the picture that cell shows, with the
//! picture's id as the foreground colour. Those cells scroll, clip and redraw
//! like text, so pictures need no redrawing of their own.
//!
//! Uses only `std`, `base64` and `ratatui`: the session host's integration
//! tests include this file by path.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier};

/// The character kitty replaces with one cell of a picture.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Most rows or columns one picture can have: one per diacritic.
pub const MAX_CELLS: u16 = 297;

/// Most base64 characters in one command.
const CHUNK: usize = 4096;

/// The diacritic for row / column `i`, in kitty's order
/// (`rowcolumn-diacritics.txt`).
pub const DIACRITICS: [char; 297] = [
    '\u{305}', '\u{30D}', '\u{30E}', '\u{310}', '\u{312}', '\u{33D}', '\u{33E}', '\u{33F}',
    '\u{346}', '\u{34A}', '\u{34B}', '\u{34C}', '\u{350}', '\u{351}', '\u{352}', '\u{357}',
    '\u{35B}', '\u{363}', '\u{364}', '\u{365}', '\u{366}', '\u{367}', '\u{368}', '\u{369}',
    '\u{36A}', '\u{36B}', '\u{36C}', '\u{36D}', '\u{36E}', '\u{36F}', '\u{483}', '\u{484}',
    '\u{485}', '\u{486}', '\u{487}', '\u{592}', '\u{593}', '\u{594}', '\u{595}', '\u{597}',
    '\u{598}', '\u{599}', '\u{59C}', '\u{59D}', '\u{59E}', '\u{59F}', '\u{5A0}', '\u{5A1}',
    '\u{5A8}', '\u{5A9}', '\u{5AB}', '\u{5AC}', '\u{5AF}', '\u{5C4}', '\u{610}', '\u{611}',
    '\u{612}', '\u{613}', '\u{614}', '\u{615}', '\u{616}', '\u{617}', '\u{657}', '\u{658}',
    '\u{659}', '\u{65A}', '\u{65B}', '\u{65D}', '\u{65E}', '\u{6D6}', '\u{6D7}', '\u{6D8}',
    '\u{6D9}', '\u{6DA}', '\u{6DB}', '\u{6DC}', '\u{6DF}', '\u{6E0}', '\u{6E1}', '\u{6E2}',
    '\u{6E4}', '\u{6E7}', '\u{6E8}', '\u{6EB}', '\u{6EC}', '\u{730}', '\u{732}', '\u{733}',
    '\u{735}', '\u{736}', '\u{73A}', '\u{73D}', '\u{73F}', '\u{740}', '\u{741}', '\u{743}',
    '\u{745}', '\u{747}', '\u{749}', '\u{74A}', '\u{7EB}', '\u{7EC}', '\u{7ED}', '\u{7EE}',
    '\u{7EF}', '\u{7F0}', '\u{7F1}', '\u{7F3}', '\u{816}', '\u{817}', '\u{818}', '\u{819}',
    '\u{81B}', '\u{81C}', '\u{81D}', '\u{81E}', '\u{81F}', '\u{820}', '\u{821}', '\u{822}',
    '\u{823}', '\u{825}', '\u{826}', '\u{827}', '\u{829}', '\u{82A}', '\u{82B}', '\u{82C}',
    '\u{82D}', '\u{951}', '\u{953}', '\u{954}', '\u{F82}', '\u{F83}', '\u{F86}', '\u{F87}',
    '\u{135D}', '\u{135E}', '\u{135F}', '\u{17DD}', '\u{193A}', '\u{1A17}', '\u{1A75}', '\u{1A76}',
    '\u{1A77}', '\u{1A78}', '\u{1A79}', '\u{1A7A}', '\u{1A7B}', '\u{1A7C}', '\u{1B6B}', '\u{1B6D}',
    '\u{1B6E}', '\u{1B6F}', '\u{1B70}', '\u{1B71}', '\u{1B72}', '\u{1B73}', '\u{1CD0}', '\u{1CD1}',
    '\u{1CD2}', '\u{1CDA}', '\u{1CDB}', '\u{1CE0}', '\u{1DC0}', '\u{1DC1}', '\u{1DC3}', '\u{1DC4}',
    '\u{1DC5}', '\u{1DC6}', '\u{1DC7}', '\u{1DC8}', '\u{1DC9}', '\u{1DCB}', '\u{1DCC}', '\u{1DD1}',
    '\u{1DD2}', '\u{1DD3}', '\u{1DD4}', '\u{1DD5}', '\u{1DD6}', '\u{1DD7}', '\u{1DD8}', '\u{1DD9}',
    '\u{1DDA}', '\u{1DDB}', '\u{1DDC}', '\u{1DDD}', '\u{1DDE}', '\u{1DDF}', '\u{1DE0}', '\u{1DE1}',
    '\u{1DE2}', '\u{1DE3}', '\u{1DE4}', '\u{1DE5}', '\u{1DE6}', '\u{1DFE}', '\u{20D0}', '\u{20D1}',
    '\u{20D4}', '\u{20D5}', '\u{20D6}', '\u{20D7}', '\u{20DB}', '\u{20DC}', '\u{20E1}', '\u{20E7}',
    '\u{20E9}', '\u{20F0}', '\u{2CEF}', '\u{2CF0}', '\u{2CF1}', '\u{2DE0}', '\u{2DE1}', '\u{2DE2}',
    '\u{2DE3}', '\u{2DE4}', '\u{2DE5}', '\u{2DE6}', '\u{2DE7}', '\u{2DE8}', '\u{2DE9}', '\u{2DEA}',
    '\u{2DEB}', '\u{2DEC}', '\u{2DED}', '\u{2DEE}', '\u{2DEF}', '\u{2DF0}', '\u{2DF1}', '\u{2DF2}',
    '\u{2DF3}', '\u{2DF4}', '\u{2DF5}', '\u{2DF6}', '\u{2DF7}', '\u{2DF8}', '\u{2DF9}', '\u{2DFA}',
    '\u{2DFB}', '\u{2DFC}', '\u{2DFD}', '\u{2DFE}', '\u{2DFF}', '\u{A66F}', '\u{A67C}', '\u{A67D}',
    '\u{A6F0}', '\u{A6F1}', '\u{A8E0}', '\u{A8E1}', '\u{A8E2}', '\u{A8E3}', '\u{A8E4}', '\u{A8E5}',
    '\u{A8E6}', '\u{A8E7}', '\u{A8E8}', '\u{A8E9}', '\u{A8EA}', '\u{A8EB}', '\u{A8EC}', '\u{A8ED}',
    '\u{A8EE}', '\u{A8EF}', '\u{A8F0}', '\u{A8F1}', '\u{AAB0}', '\u{AAB2}', '\u{AAB3}', '\u{AAB7}',
    '\u{AAB8}', '\u{AABE}', '\u{AABF}', '\u{AAC1}', '\u{FE20}', '\u{FE21}', '\u{FE22}', '\u{FE23}',
    '\u{FE24}', '\u{FE25}', '\u{FE26}', '\u{10A0F}', '\u{10A38}', '\u{1D185}', '\u{1D186}', '\u{1D187}',
    '\u{1D188}', '\u{1D189}', '\u{1D1AA}', '\u{1D1AB}', '\u{1D1AC}', '\u{1D1AD}', '\u{1D242}', '\u{1D243}',
    '\u{1D244}',
];

/// The picture ids of a slot, first and last. A session host gives each tab a
/// slot of its own, so the tabs' ids never clash; slot 0 is a gaviero outside
/// any host.
pub fn slot_range(slot: u8) -> (u32, u32) {
    let base = u32::from(slot) << 16;
    (base | 1, base | 0xFFFF)
}

/// The commands that send `png` as picture `id`, `cols` × `rows` cells large.
pub fn transmit(id: u32, cols: u16, rows: u16, png: &[u8]) -> Vec<u8> {
    let data = STANDARD.encode(png);
    let mut out = Vec::with_capacity(data.len() + data.len() / CHUNK * 16 + 80);
    let mut chunks = data.as_bytes().chunks(CHUNK).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        let keys = if first {
            format!("\x1b_Ga=T,U=1,q=2,f=100,t=d,i={id},c={cols},r={rows},m={more};")
        } else {
            format!("\x1b_Gm={more},q=2;")
        };
        first = false;
        out.extend_from_slice(keys.as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// The command that deletes picture `id` and frees its data.
pub fn delete(id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").into_bytes()
}

/// The command that deletes every picture with an id in `lo..=hi`.
pub fn delete_range(lo: u32, hi: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=R,x={lo},y={hi},q=2\x1b\\").into_bytes()
}

/// Draw row `row` of picture `id`, which is `cols` cells wide, with its left
/// edge at `(x, y)`. Cells outside `area` or the buffer are left out. The
/// cells keep their background, for a picture with transparent parts.
pub fn paint_row(buf: &mut Buffer, area: Rect, x: u16, y: u16, id: u32, row: u16, cols: u16) {
    let area = area.intersection(buf.area);
    if y < area.y || y >= area.bottom() {
        return;
    }
    let Some(row_mark) = DIACRITICS.get(usize::from(row)) else {
        return;
    };
    let [_, r, g, b] = id.to_be_bytes();
    for (col, col_mark) in (0..cols).zip(DIACRITICS) {
        let cx = x.saturating_add(col);
        if cx < area.x {
            continue;
        }
        if cx >= area.right() {
            break;
        }
        let cell = &mut buf[(cx, y)];
        cell.set_symbol(&String::from_iter([PLACEHOLDER, *row_mark, col_mark]));
        cell.fg = Color::Rgb(r, g, b);
        cell.modifier = Modifier::empty();
    }
}

/// Most bytes of one command a [`Splitter`] looks at: longer ones are not
/// gaviero's.
const MAX_COMMAND: usize = 8 * 1024;

/// A command with no end in this many bytes is not one: what follows is text.
const MAX_UNFINISHED: usize = 1024 * 1024;

/// Most bytes of commands held for one picture. `image_file` keeps the
/// pictures it makes below it.
pub const MAX_PICTURE: usize = 16 * 1024 * 1024;

const ESC: u8 = 0x1b;

/// What [`Splitter::push`] made of some bytes.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Split {
    /// Everything that is not a picture command, unchanged.
    pub text: Vec<u8>,
    /// The picture commands to pass on, unchanged.
    pub pictures: Vec<u8>,
}

/// Takes the picture commands out of a program's output, for a session host:
/// its terminal emulator has no use for them, but the terminal the host runs
/// in needs them. Passed on are only the commands this module writes, with
/// ids of one slot, and a picture only once it is complete, so the pictures
/// of two tabs never mix. Other picture commands are dropped.
pub struct Splitter {
    ids: (u32, u32),
    at: At,
    /// The command being read, without its `ESC _G`.
    command: Vec<u8>,
    /// How many bytes of it there were: it may be longer than what is kept.
    seen: usize,
    /// The commands of a picture whose last one has not come yet.
    picture: Option<Vec<u8>>,
}

/// Where in the byte stream a [`Splitter`] is.
#[derive(Clone, Copy)]
enum At {
    Text,
    /// After `ESC`.
    Escape,
    /// After `ESC _`.
    Apc,
    /// After `ESC _G`.
    Command,
    /// After an `ESC` inside a command.
    CommandEscape,
}

/// What a picture command does. `more`: the picture goes on in the next one.
enum Command {
    Send { more: bool },
    Continue { more: bool },
    Delete,
}

impl Splitter {
    pub fn new(slot: u8) -> Self {
        Splitter {
            ids: slot_range(slot),
            at: At::Text,
            command: Vec::new(),
            seen: 0,
            picture: None,
        }
    }

    pub fn push(&mut self, mut bytes: &[u8]) -> Split {
        let mut out = Split::default();
        while let Some((&byte, rest)) = bytes.split_first() {
            match self.at {
                At::Text => {
                    let run = bytes.iter().position(|&b| b == ESC);
                    let (text, after) = bytes.split_at(run.unwrap_or(bytes.len()));
                    out.text.extend_from_slice(text);
                    // The `ESC` itself.
                    bytes = after.get(1..).unwrap_or_default();
                    if run.is_some() {
                        self.at = At::Escape;
                    }
                    continue;
                }
                At::Escape if byte == b'_' => self.at = At::Apc,
                At::Escape => {
                    out.text.push(ESC);
                    self.at = At::Text;
                    continue;
                }
                At::Apc if byte == b'G' => {
                    self.at = At::Command;
                    self.command.clear();
                    self.seen = 0;
                }
                At::Apc => {
                    out.text.extend_from_slice(b"\x1b_");
                    self.at = At::Text;
                    continue;
                }
                At::CommandEscape if byte == b'\\' => {
                    self.at = At::Text;
                    self.end_command(&mut out.pictures);
                }
                At::Command | At::CommandEscape => {
                    self.at = if byte == ESC { At::CommandEscape } else { At::Command };
                    self.seen += 1;
                    if self.command.len() <= MAX_COMMAND {
                        self.command.push(byte);
                    }
                    if self.seen >= MAX_UNFINISHED {
                        self.at = At::Text;
                        self.picture = None;
                    }
                }
            }
            bytes = rest;
        }
        out
    }

    /// A command has ended: pass it on, keep it until its picture is
    /// complete, or drop it.
    fn end_command(&mut self, out: &mut Vec<u8>) {
        // Its `ESC \`.
        self.command.pop();
        let picture = self.picture.take();
        let command = match parse(&self.command, self.ids) {
            Some(command) if self.command.len() <= MAX_COMMAND => command,
            // Nothing of a picture one command of which is dropped gets out.
            _ => return,
        };
        let (mut bytes, more) = match (command, picture) {
            (Command::Delete, _) => (Vec::new(), false),
            (Command::Send { more }, _) => (Vec::new(), more),
            (Command::Continue { more }, Some(picture)) => (picture, more),
            (Command::Continue { .. }, None) => return,
        };
        bytes.extend_from_slice(b"\x1b_G");
        bytes.extend_from_slice(&self.command);
        bytes.extend_from_slice(b"\x1b\\");
        if bytes.len() > MAX_PICTURE {
            return;
        }
        if more {
            self.picture = Some(bytes);
        } else {
            out.append(&mut bytes);
        }
    }
}

/// What `command` (without `ESC _G` and `ESC \`) does, `None` unless it has
/// one of the forms [`transmit`], [`delete`] and [`delete_range`] write, for
/// pictures with an id in `ids`.
fn parse(command: &[u8], ids: (u32, u32)) -> Option<Command> {
    let command = std::str::from_utf8(command).ok()?;
    let (keys, payload) = command.split_once(';').unwrap_or((command, ""));
    let mut fields: Vec<(&str, &str)> = keys
        .split(',')
        .map(|key| key.split_once('='))
        .collect::<Option<_>>()?;
    let mut take = |name: &str| {
        let at = fields.iter().position(|(key, _)| *key == name)?;
        Some(fields.swap_remove(at).1)
    };
    let number = |value: Option<&str>| -> Option<u32> {
        value.filter(|v| v.bytes().all(|b| b.is_ascii_digit()))?.parse().ok()
    };
    let more = |value: Option<&str>| match value {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    };
    let ours = |id: &u32| (ids.0..=ids.1).contains(id);
    let cells = |n: &u32| (1..=u32::from(MAX_CELLS)).contains(n);

    // No answers: they would reach the host as typed text.
    (take("q") == Some("2")).then_some(())?;
    let parsed = match take("a") {
        Some("T") => {
            let fixed = [("U", "1"), ("f", "100"), ("t", "d")];
            fixed.iter().all(|&(key, value)| take(key) == Some(value)).then_some(())?;
            number(take("i")).filter(ours)?;
            number(take("c")).filter(cells)?;
            number(take("r")).filter(cells)?;
            let more = more(take("m").or(Some("0")))?;
            Command::Send { more }
        }
        Some("d") => {
            match take("d") {
                Some("I") => {
                    number(take("i")).filter(ours)?;
                }
                Some("R") => {
                    number(take("x")).filter(ours)?;
                    number(take("y")).filter(ours)?;
                }
                _ => return None,
            }
            payload.is_empty().then_some(())?;
            Command::Delete
        }
        Some(_) => return None,
        None => Command::Continue {
            more: more(take("m"))?,
        },
    };
    let base64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
    (fields.is_empty() && payload.len() <= CHUNK && payload.bytes().all(base64)).then_some(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transmit_splits_into_4096_byte_chunks() {
        // 6144 bytes are exactly 8192 base64 characters; one more byte starts
        // a third chunk.
        let png: Vec<u8> = (0..6145u32).map(|i| i as u8).collect();
        let data = STANDARD.encode(&png);
        assert_eq!(data.len(), 8196);
        let want = format!(
            "\x1b_Ga=T,U=1,q=2,f=100,t=d,i=65538,c=7,r=3,m=1;{}\x1b\\\
             \x1b_Gm=1,q=2;{}\x1b\\\
             \x1b_Gm=0,q=2;{}\x1b\\",
            &data[..4096],
            &data[4096..8192],
            &data[8192..]
        );
        assert!(transmit(65538, 7, 3, &png) == want.as_bytes());

        let want = "\x1b_Ga=T,U=1,q=2,f=100,t=d,i=1,c=2,r=1,m=0;AQID\x1b\\";
        assert_eq!(transmit(1, 2, 1, &[1, 2, 3]), want.as_bytes());
        assert_eq!(delete(7), b"\x1b_Ga=d,d=I,i=7,q=2\x1b\\");
        let (lo, hi) = slot_range(1);
        assert_eq!(delete_range(lo, hi), b"\x1b_Ga=d,d=R,x=65537,y=131071,q=2\x1b\\");
        assert_eq!(slot_range(0), (1, 0xFFFF));
    }

    #[test]
    fn paint_row_draws_id_and_index_and_clips() {
        let bg = Color::Rgb(9, 9, 9);
        let mut buf = Buffer::empty(Rect::new(0, 0, 10, 4));
        for cell in &mut buf.content {
            cell.bg = bg;
            cell.modifier = Modifier::UNDERLINED;
        }
        let area = Rect::new(1, 1, 5, 2);
        paint_row(&mut buf, area, 3, 2, 0x0102_0304 & 0xFF_FFFF, 2, 8);
        for x in 0..10 {
            let cell = &buf[(x, 2)];
            if (3..6).contains(&x) {
                let col = DIACRITICS[usize::from(x - 3)];
                assert_eq!(cell.symbol(), String::from_iter([PLACEHOLDER, DIACRITICS[2], col]));
                assert_eq!(cell.fg, Color::Rgb(2, 3, 4));
                assert_eq!(cell.bg, bg, "the background is kept");
                assert_eq!(cell.modifier, Modifier::empty());
            } else {
                assert_eq!(cell.symbol(), " ", "column {x} is outside the area");
            }
        }
        // Rows outside the area, the buffer, or kitty's table draw nothing.
        let before = buf.clone();
        paint_row(&mut buf, area, 1, 0, 5, 0, 3);
        paint_row(&mut buf, area, 1, 3, 5, 0, 3);
        paint_row(&mut buf, Rect::new(0, 0, 99, 99), 1, 50, 5, 0, 3);
        paint_row(&mut buf, area, 1, 1, 5, MAX_CELLS, 3);
        assert_eq!(buf, before);
    }

    /// What `stream` is split into when it arrives cut at `cuts`.
    fn split(slot: u8, stream: &[u8], cuts: &[usize]) -> Split {
        let mut splitter = Splitter::new(slot);
        let mut all = Split::default();
        let mut from = 0;
        for &to in cuts.iter().chain([&stream.len()]) {
            let part = splitter.push(&stream[from..to]);
            all.text.extend(part.text);
            all.pictures.extend(part.pictures);
            from = to;
        }
        all
    }

    #[test]
    fn splitter_gives_the_same_output_at_every_cut() {
        let png: Vec<u8> = (0..6145u32).map(|i| (i * 7) as u8).collect();
        let one = transmit(65537, 4, 3, &png);
        let two = transmit(65538, 297, 1, &png);
        let pieces: [(&[u8], bool); 9] = [
            (b"plain \xc3\xa9 text\x1b[1;31mred\x1b[0m\x1b]2;title\x1b\\", false),
            (&one, true),
            (b"\x1b_Xnot a picture\x1b\\\x1b\x1b[m\x1b", false),
            (&delete(65537), true),
            (b"\x1b]8;;file:///x\x07link\x1b]8;;\x07\r\n\x1b_", false),
            (&two, true),
            (&delete_range(65537, 131071), true),
            (b"\x1b_G", false), // together with the next: an unknown command
            (b"a=q,i=1;AAAA\x1b\\the end", false),
        ];
        let stream: Vec<u8> = pieces.iter().flat_map(|(bytes, _)| bytes.to_vec()).collect();
        let mut want = Split::default();
        for (bytes, picture) in &pieces[..7] {
            let to = if *picture { &mut want.pictures } else { &mut want.text };
            to.extend_from_slice(bytes);
        }
        want.text.extend_from_slice(b"the end");

        assert!(split(1, &stream, &[]) == want);
        for cut in 0..=stream.len() {
            assert!(split(1, &stream, &[cut]) == want, "cut at {cut}");
        }
        let every: Vec<usize> = (0..stream.len()).collect();
        assert!(split(1, &stream, &every) == want, "byte by byte");
    }

    #[test]
    fn splitter_drops_what_gaviero_never_sends() {
        let dropped = |command: &str| {
            let stream = format!("a\x1b_G{command}\x1b\\b");
            split(1, stream.as_bytes(), &[]) == Split { text: b"ab".to_vec(), pictures: Vec::new() }
        };
        let good = "a=T,U=1,q=2,f=100,t=d,i=65537,c=4,r=3,m=0;AAAA";
        assert!(!dropped(good));
        assert!(!dropped("a=T,U=1,q=2,f=100,t=d,i=65537,c=4,r=3;AAAA"), "m may be left out");
        for (from, to) in [
            ("t=d", "t=f"),
            ("t=d", "t=s"),
            (",t=d", ""),
            (",U=1", ""),
            ("U=1", "U=0"),
            (",q=2", ""),
            ("q=2", "q=1"),
            ("f=100", "f=24"),
            ("a=T", "a=t"),
            ("a=T", "a=q"),
            ("i=65537", "i=1"),
            ("i=65537", "i=131073"),
            ("i=65537", "i=65536"),
            ("i=65537", "i=+65537"),
            ("i=65537", "i=99999999999"),
            (",i=65537", ""),
            ("c=4", "c=298"),
            ("c=4", "c=0"),
            (",r=3", ""),
            ("m=0", "m=2"),
            ("m=0", "m=0,o=z"),
            ("m=0", "m=0,m=1"),
            ("m=0", "m=0,"),
            ("AAAA", "AA AA"),
            ("AAAA", "AA\x1b[mAA"),
            ("AAAA", "AA\u{e9}A"),
        ] {
            let bad = good.replace(from, to);
            assert_ne!(bad, good);
            assert!(dropped(&bad), "{bad:?}");
        }
        for bad in [
            "a=d,q=2",
            "a=d,d=A,q=2",
            "a=d,d=i,i=65537,q=2",
            "a=d,d=I,i=1,q=2",
            "a=d,d=I,i=65537",
            "a=d,d=I,i=65537,q=2;AAAA",
            "a=d,d=R,x=1,y=131071,q=2",
            "a=d,d=R,x=65537,y=16777215,q=2",
            "a=p,i=65537,q=2",
            "m=0,q=2;AAAA",
            "",
        ] {
            assert!(dropped(bad), "{bad:?}");
        }
        assert!(dropped(&good.replace("AAAA", &"A".repeat(4097))));
        assert!(dropped(&good.replace("AAAA", &"A".repeat(9000))));
    }

    #[test]
    fn splitter_holds_a_picture_until_its_last_chunk() {
        let sent = transmit(65537, 4, 3, &[7; 6145]);
        let last = rfind(&sent, b"\x1b_G").unwrap();
        let mut splitter = Splitter::new(1);
        let early = splitter.push(&[&sent[..last], b"text".as_slice()].concat());
        assert_eq!(early, Split { text: b"text".to_vec(), pictures: Vec::new() });
        assert!(splitter.push(&sent[last..]) == Split { text: Vec::new(), pictures: sent.clone() });

        // Cut off by another picture, or by something dropped: what comes
        // out is still whole pictures only.
        let other = transmit(65538, 1, 1, b"x");
        for between in [other.clone(), b"\x1b_Ga=T,t=f;AAAA\x1b\\".to_vec()] {
            let mut splitter = Splitter::new(1);
            splitter.push(&sent[..last]);
            let out = splitter.push(&[between.as_slice(), &sent[last..]].concat());
            let want = if between == other { other.clone() } else { Vec::new() };
            assert!(out.pictures == want && out.text.is_empty());
            assert!(splitter.push(&other).pictures == other);
        }
    }

    #[test]
    fn splitter_drops_an_oversized_picture() {
        let big = transmit(65537, 4, 3, &vec![7; MAX_PICTURE / 4 * 3]);
        assert!(big.len() > MAX_PICTURE);
        let fits = transmit(65538, 4, 3, &vec![7; MAX_PICTURE / 4 * 3 - 100_000]);
        let mut splitter = Splitter::new(1);
        let mut out = splitter.push(&[&big, b"after".as_slice()].concat());
        assert!(out.pictures.is_empty() && out.text == b"after");
        out = splitter.push(&fits);
        assert!(out.pictures == fits && out.text.is_empty());
    }

    #[test]
    fn splitter_recovers_from_an_unfinished_command() {
        let picture = transmit(65537, 4, 3, b"png");
        // One too long is dropped up to its end...
        let mut splitter = Splitter::new(1);
        let long = format!("a\x1b_G{}\x1b\\b", "A".repeat(100_000));
        let out = splitter.push(&[long.as_bytes(), &picture].concat());
        assert!(out.text == b"ab" && out.pictures == picture);
        // ...one that never ends does not swallow the output for ever.
        let mut splitter = Splitter::new(1);
        let start = [&picture[..picture.len() - 2], &vec![b'A'; 2 * 1024 * 1024]].concat();
        assert!(splitter.push(&start).pictures.is_empty());
        let out = splitter.push(&[b"text".as_slice(), &picture].concat());
        assert!(out.text == b"text" && out.pictures == picture);
    }

    fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).rposition(|w| w == needle)
    }
}
