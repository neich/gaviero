//! PDF files, read with poppler's command line tools. Every call starts a
//! process and waits for it: for a [`Job`](super::Job), off the main thread.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gaviero_core::util::spawn::isolate_console_std;

/// Longest a tool may take.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Widest page made, in pixels.
const MAX_WIDTH: u32 = 1800;

/// Whether `path` names a PDF file.
pub(crate) fn is_pdf(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The size of every page of the PDF at `path`, in points, as it is shown
/// (a page turned on its side has its width and height swapped).
pub(super) fn pages(path: &Path) -> Result<Vec<(f32, f32)>, String> {
    let out = run("pdfinfo", &["-f", "1", "-l", "99999"], path, &[], TIMEOUT)?;
    let pages = parse_pages(&String::from_utf8_lossy(&out));
    if pages.is_empty() {
        return Err("no pages".to_string());
    }
    Ok(pages)
}

/// Page `page` (from 1) of the PDF at `path` as a PNG `width_px` wide.
pub(super) fn page_png(path: &Path, page: u32, width_px: u32) -> Result<Vec<u8>, String> {
    let page = page.to_string();
    let width = width_px.clamp(1, MAX_WIDTH).to_string();
    // `-cropbox`: the part of the page that is shown, which is also the part
    // `pdfinfo` gives the size of.
    let before = [
        "-png", "-singlefile", "-cropbox", "-f", &page, "-l", &page, "-scale-to-x", &width,
        "-scale-to-y", "-1",
    ];
    run("pdftocairo", &before, path, &["-"], TIMEOUT)
}

/// The page sizes in what `pdfinfo` prints.
fn parse_pages(text: &str) -> Vec<(f32, f32)> {
    let mut pages: Vec<(f32, f32)> = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words[..] {
            ["Page", _, "size:", w, "x", h, "pts", ..] => {
                let points = |n: &str| n.parse().unwrap_or(0.0f32).clamp(1.0, 100_000.0);
                pages.push((points(w), points(h)));
            }
            ["Page", _, "rot:", "90" | "270"] => {
                if let Some(last) = pages.last_mut() {
                    *last = (last.1, last.0);
                }
            }
            _ => {}
        }
    }
    pages
}

/// What `program <before> <path> <after>` writes to its standard output.
fn run(
    program: &str,
    before: &[&str],
    path: &Path,
    after: &[&str],
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    // So that it is never taken for an option.
    if !path.is_absolute() {
        return Err("not a full path".to_string());
    }
    let mut command = Command::new(program);
    command
        .args(before)
        .arg(path)
        .args(after)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_console_std(&mut command);
    let mut child = command.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            "PDF needs poppler-utils (pdfinfo, pdftocairo)".to_string()
        }
        _ => format!("{program}: {e}"),
    })?;
    let out = read_all(child.stdout.take());
    let errors = read_all(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| format!("{program}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("timed out".to_string());
            }
        }
    };
    let out = out.join().unwrap_or_default();
    if status.success() {
        return Ok(out);
    }
    let errors = errors.join().unwrap_or_default();
    let errors = String::from_utf8_lossy(&errors);
    let last = errors.lines().map(str::trim).rfind(|line| !line.is_empty());
    Err(last.map_or_else(|| format!("{program} failed"), str::to_string))
}

/// Read `pipe` to its end, so that its writer never waits for a reader.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// Whether poppler's tools are here. A test that needs them is skipped where
/// they are not.
#[cfg(test)]
pub(crate) fn has_poppler() -> bool {
    let found = Command::new("pdftocairo").arg("-v").output().is_ok();
    if !found {
        println!("skipped: pdftocairo is not installed");
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pictures::tests::pdf;

    #[test]
    fn pdfinfo_output_is_parsed() {
        let text = "Title:           Page 1 size: 1 x 1 pts\n\
            Pages:           4\n\
            Page    1 size:  612 x 792 pts (letter)\n\
            Page    1 rot:   0\n\
            Page    2 size:  400.5 x 200 pts\n\
            Page    2 rot:   90\n\
            Page    3 size:  595.276 x 841.89 pts (A4)\n\
            Page    3 rot:   180\n\
            Page    4 size:  0 x 792 pts\n\
            Page    4 rot:   270\n\
            File size:       690 bytes\n";
        assert_eq!(
            parse_pages(text),
            [(612.0, 792.0), (200.0, 400.5), (595.276, 841.89), (792.0, 1.0)]
        );
        assert!(parse_pages("Pages:           1\n").is_empty());
        // Thousands of pages: the numbers run up to the words beside them.
        assert_eq!(parse_pages("Page 12345 size:  10 x 20 pts\n"), [(10.0, 20.0)]);
    }

    #[test]
    fn a_broken_pdf_says_why() {
        if !has_poppler() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [("empty.pdf", ""), ("text.pdf", "Not a PDF at all.\n")] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            for why in [pages(&path).unwrap_err(), page_png(&path, 1, 100).unwrap_err()] {
                assert!(why.len() > 5, "{name}: {why:?}");
                assert!(!why.contains("poppler-utils") && !why.contains('\n'), "{name}: {why:?}");
            }
        }
        assert!(pages(&dir.path().join("gone.pdf")).unwrap_err().contains("gone.pdf"));
        assert_eq!(pages(Path::new("-v")), Err("not a full path".to_string()));
    }

    #[test]
    fn a_missing_tool_says_what_to_install() {
        let path = std::env::temp_dir().join("a.pdf");
        let why = run("gaviero-no-such-program", &[], &path, &[], TIMEOUT).unwrap_err();
        assert_eq!(why, "PDF needs poppler-utils (pdfinfo, pdftocairo)");
    }

    #[cfg(unix)]
    #[test]
    fn a_tool_that_hangs_is_stopped() {
        let start = Instant::now();
        let path = Path::new("/dev/null");
        let hangs = run("tail", &["-f"], path, &[], Duration::from_millis(50));
        assert_eq!(hangs, Err("timed out".to_string()));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_pdf_page_becomes_a_png() {
        if !has_poppler() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two.pdf");
        let cropped = "/MediaBox[0 0 600 800]/CropBox[100 100 500 300]";
        let turned = "/MediaBox[0 0 400 100]/Rotate 90";
        std::fs::write(&path, pdf(&[cropped, turned])).unwrap();
        assert_eq!(pages(&path), Ok(vec![(400.0, 200.0), (100.0, 400.0)]));
        for (page, want) in [(1, (200, 100)), (2, (200, 800))] {
            let png = page_png(&path, page, 200).unwrap();
            let size = image::load_from_memory(&png).unwrap().into_rgb8().dimensions();
            // poppler may round a pixel up.
            assert!(size.0.abs_diff(want.0) <= 1 && size.1.abs_diff(want.1) <= 1, "{size:?}");
        }
        assert!(page_png(&path, 3, 200).is_err(), "it has two pages");
    }
}
