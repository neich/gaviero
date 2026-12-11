//! Image files, and the first page of PDF files, as pictures: find the file a
//! document names, decode it, fit it into cells. Runs in a
//! [`Job`](super::Job), off the main thread.

use std::path::{Path, PathBuf};

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, RgbImage};

use super::{Image, kitty, pdf};

/// Largest file read.
const MAX_BYTES: u64 = 50 * 1024 * 1024;

/// Largest image decoded, in bytes of pixels (what `image` itself allows).
const MAX_DECODED: u64 = 512 * 1024 * 1024;

/// Largest PNG sent. In base64 it still passes a session host, which drops
/// pictures over [`kitty::MAX_PICTURE`].
const MAX_PNG: usize = kitty::MAX_PICTURE / 8 * 5;

/// The image types that can be shown, by file extension.
const EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

/// What `\includegraphics{plot}` may leave out, in the order it is tried.
const LATEX_EXTENSIONS: [&str; 4] = ["pdf", "png", "jpg", "jpeg"];

/// Whether `path` names an image file that can be shown.
pub(crate) fn is_image(path: &Path) -> bool {
    has_extension(path, &EXTENSIONS)
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions.iter().any(|known| e.eq_ignore_ascii_case(known)))
}

/// A file to look for, as [`Key::File`](super::Key::File) names it.
pub(super) struct Wanted<'a> {
    pub target: &'a str,
    pub base: Option<&'a Path>,
    pub latex: bool,
    /// The folders pictures may come from, besides `base`.
    pub allowed: &'a [PathBuf],
}

/// The file `wanted` names. Its path is also pushed on `found`, spelled the
/// ways a file watcher may report it, even when the file is then refused.
pub(super) fn find(wanted: &Wanted, found: &mut Vec<PathBuf>) -> Result<PathBuf, String> {
    let target = wanted.target;
    if target.contains("://") || target.starts_with("data:") {
        return Err("not a file".to_string());
    }
    let spelled = candidates(wanted)
        .into_iter()
        .find(|path| path.is_file())
        .ok_or("not found")?;
    let real = canonical(&spelled).map_err(|e| e.to_string())?;
    found.push(real.clone());
    if spelled != real {
        found.push(spelled);
    }
    let inside = wanted
        .allowed
        .iter()
        .map(PathBuf::as_path)
        .chain(wanted.base)
        .filter_map(|folder| canonical(folder).ok())
        .any(|folder| real.starts_with(folder));
    if !inside {
        return Err("outside the workspace".to_string());
    }
    if !is_image(&real) && !pdf::is_pdf(&real) {
        return Err("not an image gaviero can show".to_string());
    }
    Ok(real)
}

/// Every path `wanted` may mean, best first.
fn candidates(wanted: &Wanted) -> Vec<PathBuf> {
    let target = Path::new(wanted.target);
    let folders: Vec<&Path> = if target.is_absolute() {
        vec![Path::new("")]
    } else {
        let allowed = wanted.allowed.iter().map(PathBuf::as_path);
        let mut folders = Vec::from_iter(wanted.base);
        if let Some(base) = wanted.base.filter(|_| wanted.latex) {
            // A chapter in a folder of its own names its figures from the
            // folder of the document that includes it.
            let inside = |folder: &&Path| allowed.clone().any(|a| folder.starts_with(a));
            folders.extend(base.ancestors().skip(1).take_while(inside));
        }
        folders.extend(allowed);
        folders
    };
    let mut names = vec![target.to_path_buf()];
    if wanted.latex {
        names.extend(LATEX_EXTENSIONS.map(|ext| PathBuf::from(format!("{}.{ext}", wanted.target))));
    }
    folders
        .iter()
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .collect()
}

fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    gaviero_core::util::fs::canonicalize_simplified(path)
}

/// `path`, spelled the ways a file watcher may report it.
pub(super) fn spellings(path: &Path) -> Vec<PathBuf> {
    let real = canonical(path).ok().filter(|real| real != path);
    real.into_iter().chain([path.to_path_buf()]).collect()
}

/// Read the image at `path`, at most `max` (columns, rows) large.
pub(super) fn load(path: &Path, max: (u16, u16), cell_px: (u16, u16)) -> Result<Image, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_BYTES {
        return Err(format!("too large ({} MB)", size / (1024 * 1024)));
    }
    if pdf::is_pdf(path) {
        return first_page(path, max, cell_px);
    }
    let image = decode(path).map_err(|e| e.to_string())?;
    let (size, cols, rows) = in_cells(image.dimensions(), max, cell_px)?;
    let png = png_within(&image, size, MAX_PNG)?;
    Ok(Image { png, cols, rows })
}

/// A PDF figure: its first page, as large as it would be printed.
fn first_page(path: &Path, max: (u16, u16), cell_px: (u16, u16)) -> Result<Image, String> {
    let points = *pdf::pages(path)?.first().ok_or("no pages")?;
    let px = |points: f32| (points * 96.0 / 72.0).round().max(1.0) as u32;
    let ((width, _), cols, rows) = in_cells((px(points.0), px(points.1)), max, cell_px)?;
    let png = small_enough(pdf::page_png(path, 1, width)?)?;
    Ok(Image { png, cols, rows })
}

fn decode(path: &Path) -> image::ImageResult<RgbImage> {
    // By content: a PNG named `.jpg` is still read.
    let mut decoder = ImageReader::open(path)?.with_guessed_format()?.into_decoder()?;
    if decoder.total_bytes() > MAX_DECODED {
        return Err(image::ImageError::Limits(
            image::error::LimitError::from_kind(image::error::LimitErrorKind::DimensionError),
        ));
    }
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(on_white(image))
}

/// The image on a white page: black lines on nothing would vanish on the dark
/// theme.
fn on_white(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0.map(u32::from);
        let over = |c: u32| ((c * a + 255 * (255 - a) + 127) / 255) as u8;
        image::Rgb([over(r), over(g), over(b)])
    })
}

/// The pixels, columns and rows of a picture of `natural` pixels in at most
/// `max` cells: scaled down to fit, never up.
fn in_cells(
    natural: (u32, u32),
    max: (u16, u16),
    cell_px: (u16, u16),
) -> Result<((u32, u32), u16, u16), String> {
    if natural.0 == 0 || natural.1 == 0 {
        return Err("empty".to_string());
    }
    let cells = |n: u16| u32::from(n.clamp(1, kitty::MAX_CELLS));
    let (cell_w, cell_h) = (u32::from(cell_px.0), u32::from(cell_px.1));
    let (w, h) = fit(natural, (cells(max.0) * cell_w, cells(max.1) * cell_h));
    Ok(((w, h), w.div_ceil(cell_w) as u16, h.div_ceil(cell_h) as u16))
}

/// `png`, or a smaller one of the same picture when it is too large to send.
pub(super) fn small_enough(png: Vec<u8>) -> Result<Vec<u8>, String> {
    if png.len() <= MAX_PNG {
        return Ok(png);
    }
    let image = image::load_from_memory(&png).map_err(|e| e.to_string())?;
    let image = on_white(image);
    png_within(&image, image.dimensions(), MAX_PNG)
}

/// `image` as a PNG of `size` pixels, or of fewer when it would take more than
/// `limit` bytes: the terminal enlarges it to its cells again.
pub(super) fn png_within(image: &RgbImage, size: (u32, u32), limit: usize) -> Result<Vec<u8>, String> {
    let (mut w, mut h) = size;
    loop {
        let scaled;
        let pixels = if (w, h) == image.dimensions() {
            image
        } else {
            scaled = image::imageops::resize(image, w, h, image::imageops::FilterType::Triangle);
            &scaled
        };
        let png = png(pixels.as_raw(), w, h, ExtendedColorType::Rgb8)?;
        if png.len() <= limit || (w, h) == (1, 1) {
            return Ok(png);
        }
        (w, h) = ((w * 3 / 4).max(1), (h * 3 / 4).max(1));
    }
}

/// `size` reduced to fit into `max`, keeping its shape.
fn fit(size: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(max.0) / f64::from(size.0))
        .min(f64::from(max.1) / f64::from(size.1))
        .min(1.0);
    let scaled = |n: u32, most: u32| ((f64::from(n) * scale).round() as u32).clamp(1, most);
    (scaled(size.0, max.0), scaled(size.1, max.1))
}

pub(super) fn png(data: &[u8], w: u32, h: u32, color: ExtendedColorType) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Adaptive)
        .write_image(data, w, h, color)
        .map_err(|e| e.to_string())?;
    Ok(out)
}
