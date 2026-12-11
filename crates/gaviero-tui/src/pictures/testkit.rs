//! What a kitty terminal would show for a stream of bytes (tests only).
//!
//! Refers to `super::kitty` only, so the session host's integration tests can
//! include both files by path.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::kitty::{DIACRITICS, PLACEHOLDER};

/// One picture on the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub id: u32,
    /// Its size in cells, as it was sent.
    pub cols: u16,
    pub rows: u16,
    /// How many of its cells are on the screen.
    pub cells: usize,
    /// `(row, column)` of the first of them.
    pub top_left: (u16, u16),
}

/// A picture still being sent: its id, its size and the base64 so far.
struct Sending {
    id: u32,
    size: (u16, u16),
    data: String,
}

/// Run `bytes` through a `rows` × `cols` terminal and list the pictures on the
/// screen at the end, top to bottom. `Err` when the stream holds a picture
/// command gaviero does not write, or the screen a placeholder cell kitty
/// could not turn into the right part of a picture.
pub fn read_screen(bytes: &[u8], rows: u16, cols: u16) -> Result<Vec<Shown>, String> {
    let pictures = pictures_sent(bytes)?;
    let mut parser = vt100::Parser::new(rows, cols, 0);
    parser.process(bytes);
    let screen = parser.screen();
    let mut shown: Vec<Shown> = Vec::new();
    for row in 0..rows {
        // The placeholder one column to the left: its id, row and column.
        let mut left: Option<(u32, usize, usize)> = None;
        for col in 0..cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let Some(marks) = cell.contents().strip_prefix(PLACEHOLDER) else {
                left = None;
                continue;
            };
            let at = format!("cell ({row}, {col})");
            let vt100::Color::Rgb(r, g, b) = cell.fgcolor() else {
                return Err(format!("{at}: no picture id in its colour"));
            };
            let id = u32::from_be_bytes([0, r, g, b]);
            let Some(&(pic_cols, pic_rows)) = pictures.get(&id) else {
                return Err(format!("{at}: picture {id} is not in the terminal"));
            };
            let index: Option<Vec<usize>> = marks
                .chars()
                .map(|mark| DIACRITICS.iter().position(|&d| d == mark))
                .collect();
            let Some(&[pic_row, pic_col]) = index.as_deref() else {
                return Err(format!("{at}: bad row and column marks {marks:?}"));
            };
            if pic_row >= usize::from(pic_rows) || pic_col >= usize::from(pic_cols) {
                return Err(format!(
                    "{at}: ({pic_row}, {pic_col}) is outside picture {id}, {pic_cols}x{pic_rows} cells"
                ));
            }
            if let Some((left_id, left_row, left_col)) = left
                && left_id == id
                && (left_row, left_col + 1) != (pic_row, pic_col)
            {
                return Err(format!(
                    "{at}: ({pic_row}, {pic_col}) of picture {id} follows ({left_row}, {left_col})"
                ));
            }
            left = Some((id, pic_row, pic_col));
            match shown.iter_mut().find(|s| s.id == id) {
                Some(s) => s.cells += 1,
                None => shown.push(Shown {
                    id,
                    cols: pic_cols,
                    rows: pic_rows,
                    cells: 1,
                    top_left: (row, col),
                }),
            }
        }
    }
    Ok(shown)
}

/// The pictures in the terminal after `bytes`: id → size in cells.
fn pictures_sent(bytes: &[u8]) -> Result<BTreeMap<u32, (u16, u16)>, String> {
    let mut pictures = BTreeMap::new();
    let mut sending: Option<Sending> = None;
    let mut rest = bytes;
    while let Some(start) = rest.windows(3).position(|w| w == b"\x1b_G") {
        rest = &rest[start + 3..];
        let end = rest
            .windows(2)
            .position(|w| w == b"\x1b\\")
            .ok_or("an unfinished picture command")?;
        let command = std::str::from_utf8(&rest[..end]).map_err(|e| e.to_string())?;
        rest = &rest[end + 2..];
        let (keys, payload) = command.split_once(';').unwrap_or((command, ""));
        let keys: BTreeMap<&str, &str> = keys.split(',').filter_map(|k| k.split_once('=')).collect();
        let number = |key: &str| -> Result<u32, String> {
            keys.get(key)
                .and_then(|v| v.parse().ok())
                .ok_or_else(|| format!("no {key} in {command:.60?}"))
        };
        if payload.len() > 4096 {
            return Err(format!("{} bytes in one command", payload.len()));
        }
        match (keys.get("a").copied(), sending.take()) {
            (Some("T"), None) => {
                if keys.get("U") != Some(&"1") || keys.get("t") != Some(&"d") {
                    return Err(format!("not a picture sent in place: {command:.60?}"));
                }
                sending = Some(Sending {
                    id: number("i")?,
                    size: (number("c")? as u16, number("r")? as u16),
                    data: payload.to_string(),
                });
            }
            (None, Some(mut part)) => {
                part.data.push_str(payload);
                sending = Some(part);
            }
            (Some("d"), None) => {
                match keys.get("d").copied() {
                    Some("I") => {
                        pictures.remove(&number("i")?);
                    }
                    Some("R") => {
                        let range = number("x")?..=number("y")?;
                        pictures.retain(|id, _| !range.contains(id));
                    }
                    _ => return Err(format!("unknown deletion {command:.60?}")),
                }
                continue;
            }
            (_, unfinished) => {
                let id = unfinished.map(|p| p.id);
                return Err(format!("{command:.60?} out of place (picture {id:?} unfinished)"));
            }
        }
        if number("m")? == 0
            && let Some(Sending { id, size, data }) = sending.take()
        {
            let png = STANDARD.decode(&data).map_err(|e| format!("picture {id}: {e}"))?;
            if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
                return Err(format!("picture {id} is not a PNG"));
            }
            pictures.insert(id, size);
        }
    }
    match sending {
        Some(part) => Err(format!("picture {} was not sent to its end", part.id)),
        None => Ok(pictures),
    }
}

#[cfg(test)]
mod tests {
    use super::super::kitty;
    use super::*;

    /// Bytes that start like a PNG, which is all [`read_screen`] looks at.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nthe rest";

    /// A placeholder cell of picture `id`, as a terminal receives it.
    fn cell(id: u32, row: usize, col: usize) -> String {
        let [_, r, g, b] = id.to_be_bytes();
        let marks = String::from_iter([PLACEHOLDER, DIACRITICS[row], DIACRITICS[col]]);
        format!("\x1b[38;2;{r};{g};{b}m{marks}")
    }

    #[test]
    fn testkit_rejects_a_picture_that_was_never_sent() {
        let row: String = (0..3).map(|col| cell(65537, 0, col)).collect();
        let show = |commands: &[Vec<u8>], row: &str| {
            let mut bytes = commands.concat();
            bytes.extend_from_slice(format!("\x1b[2;5H{row}").as_bytes());
            read_screen(&bytes, 5, 20)
        };
        let sent = kitty::transmit(65537, 3, 2, PNG);

        assert_eq!(
            show(std::slice::from_ref(&sent), &row),
            Ok(vec![Shown { id: 65537, cols: 3, rows: 2, cells: 3, top_left: (1, 4) }])
        );
        assert!(show(&[], &row).unwrap_err().contains("not in the terminal"));
        for deletion in [kitty::delete(65537), kitty::delete_range(65537, 70000)] {
            assert!(show(&[sent.clone(), deletion], &row).is_err(), "deleted");
        }
        assert!(show(&[sent.clone(), kitty::delete(9)], &row).is_ok());
        let wide = format!("{row}{}", cell(65537, 0, 3));
        assert!(show(std::slice::from_ref(&sent), &wide).unwrap_err().contains("outside"));
        let gap = format!("{}{}", cell(65537, 0, 0), cell(65537, 0, 2));
        assert!(show(std::slice::from_ref(&sent), &gap).unwrap_err().contains("follows"));
        let not_png = kitty::transmit(65537, 3, 2, b"GIF89a");
        assert!(show(&[not_png], &row).unwrap_err().contains("not a PNG"));
        assert!(show(&[sent[..sent.len() - 1].to_vec()], "").is_err(), "unfinished");
    }
}
