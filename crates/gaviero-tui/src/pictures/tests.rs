use super::kitty;
use super::*;

/// A file picture of `target` in `dir`, at most 40×20 cells.
fn file_key(dir: &Path, target: &str) -> Key {
    Key::File {
        target: target.to_string(),
        base: Some(dir.to_path_buf()),
        latex: false,
        max: (40, 20),
    }
}

/// Write a `w` × `h` image filled with `color` (RGBA).
fn write_image(path: &Path, w: u32, h: u32, color: [u8; 4]) {
    image::RgbaImage::from_pixel(w, h, image::Rgba(color)).save(path).unwrap();
}

/// Look `key` up, run the jobs that takes, and look again.
fn load(pictures: &Pictures, key: &Key) -> Lookup {
    pictures.get(key);
    pictures.run_jobs();
    pictures.get(key)
}

fn ready(lookup: Lookup) -> Placed {
    match lookup {
        Lookup::Ready(placed) => placed,
        other => panic!("not ready: {other:?}"),
    }
}

/// The PNG the terminal was sent last, decoded.
fn sent_image(outbox: &[u8]) -> image::RgbaImage {
    use base64::Engine as _;
    let text = String::from_utf8(outbox.to_vec()).unwrap();
    let start = text.rfind("\x1b_Ga=T").expect("a picture was sent");
    let data: String = text[start..]
        .split("\x1b_G")
        .skip(1)
        .take_while(|part| part.starts_with("a=T") || part.starts_with("m="))
        .map(|part| part.split_once(';').unwrap().1.trim_end_matches("\x1b\\"))
        .collect();
    let png = base64::engine::general_purpose::STANDARD.decode(data).unwrap();
    image::load_from_memory(&png).unwrap().into_rgba8()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn support_rule() {
    // (GAVIERO_PICTURES, TERM) → slot
    for (pictures, term, want) in [
        (None, Some("xterm-kitty"), Some(0)),
        (None, Some("xterm-ghostty"), None),
        (None, Some("xterm-256color"), None),
        (None, Some("xterm-kitty-direct"), None),
        (None, None, None),
        (Some("0"), Some("xterm-kitty"), None),
        (Some("1"), Some("xterm-256color"), Some(1)),
        (Some("255"), None, Some(255)),
        (Some("256"), Some("xterm-kitty"), None),
        (Some("yes"), Some("xterm-kitty"), None),
        (Some(""), Some("xterm-kitty"), None),
    ] {
        assert_eq!(support(pictures, term), want, "{pictures:?} {term:?}");
    }
}

#[test]
fn a_picture_is_loaded_once_then_ready() {
    let dir = tempfile::tempdir().unwrap();
    write_image(&dir.path().join("a.png"), 30, 30, [255, 0, 0, 255]);
    let pictures = Pictures::for_test(3, (10, 20));
    let key = file_key(dir.path(), "a.png");

    assert_eq!(pictures.get(&key), Lookup::Waiting);
    assert_eq!(pictures.get(&key), Lookup::Waiting);
    let mut jobs = pictures.take_jobs(Instant::now());
    assert_eq!(jobs.len(), 1);
    assert!(pictures.take_jobs(Instant::now()).is_empty(), "already running");
    assert_eq!(pictures.generation(), 0);
    let Event::PictureDone(done) = jobs.remove(0).run() else {
        panic!("not a picture");
    };
    pictures.done(*done);

    let placed = ready(pictures.get(&key));
    assert_eq!(placed, Placed { id: 3 << 16 | 1, cols: 3, rows: 2 });
    assert_eq!(pictures.generation(), 1);
    assert_eq!(pictures.run_jobs(), 0, "nothing is loaded again");
    let real = gaviero_core::util::fs::canonicalize_simplified(&dir.path().join("a.png")).unwrap();
    assert_eq!(pictures.path_of(placed.id), Some(real));
    let outbox = pictures.take_outbox();
    assert!(outbox.starts_with(b"\x1b_Ga=T,U=1,q=2,f=100,t=d,i=196609,c=3,r=2,m=0;"));
    assert!(pictures.take_outbox().is_empty());

    // With pictures off nothing is ever asked for.
    let off = Pictures::off();
    assert!(matches!(load(&off, &key), Lookup::Failed(_)));
    assert!(off.take_outbox().is_empty());
}

/// Three pictures of 100×100 cells-pixels each, loaded, over a budget of two.
fn three_pictures(dir: &Path) -> (Pictures, [Placed; 3]) {
    let pictures = Pictures::for_test(0, (10, 20));
    pictures.set_budget(2 * 100 * 100 * 4);
    let placed = ["a.png", "b.png", "c.png"].map(|name| {
        write_image(&dir.join(name), 100, 100, [0, 0, 0, 255]);
        pictures.begin_frame();
        ready(load(&pictures, &file_key(dir, name)))
    });
    (pictures, placed)
}

#[test]
fn an_evicted_picture_is_sent_again_under_the_same_id() {
    let dir = tempfile::tempdir().unwrap();
    let (pictures, [a, b, c]) = three_pictures(dir.path());
    pictures.take_outbox();
    pictures.begin_frame();
    pictures.touch(b.id);
    pictures.touch(c.id);
    pictures.begin_frame();
    assert_eq!(pictures.take_outbox(), kitty::delete(a.id), "the oldest one makes room");

    // It keeps its id and size, and comes back when it is painted again.
    assert_eq!(pictures.get(&file_key(dir.path(), "a.png")), Lookup::Ready(a));
    assert_eq!(pictures.run_jobs(), 0, "not while it is off the screen");
    pictures.touch(a.id);
    assert_eq!(pictures.run_jobs(), 1);
    let sent = pictures.take_outbox();
    assert!(contains(&sent, format!("a=T,U=1,q=2,f=100,t=d,i={},", a.id).as_bytes()));
    assert_eq!(pictures.epoch(), 0, "its cells are still right");
    pictures.begin_frame();
    assert!(contains(&pictures.take_outbox(), b"a=d,d=I"), "another one makes room now");
}

#[test]
fn a_picture_on_screen_is_never_evicted() {
    let dir = tempfile::tempdir().unwrap();
    let (pictures, placed) = three_pictures(dir.path());
    pictures.take_outbox();
    for p in placed {
        pictures.touch(p.id);
    }
    pictures.begin_frame();
    assert!(pictures.take_outbox().is_empty(), "all three were in the last frame");
    pictures.touch(placed[0].id);
    pictures.begin_frame();
    let deleted = pictures.take_outbox();
    assert!(!contains(&deleted, &kitty::delete(placed[0].id)));
    assert!(contains(&deleted, &kitty::delete(placed[1].id)));
}

#[test]
fn forget_drops_a_changed_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.png");
    write_image(&path, 30, 30, [255, 0, 0, 255]);
    write_image(&dir.path().join("b.png"), 30, 30, [255, 0, 0, 255]);
    let pictures = Pictures::for_test(0, (10, 20));
    let key = file_key(dir.path(), "a.png");
    let old = ready(load(&pictures, &key));
    let other = ready(load(&pictures, &file_key(dir.path(), "b.png")));
    pictures.take_outbox();

    pictures.forget(&dir.path().join("unrelated.png"));
    assert_eq!(pictures.epoch(), 0);
    write_image(&path, 60, 60, [0, 255, 0, 255]);
    pictures.forget(&path);
    assert_eq!(pictures.epoch(), 1);
    assert_eq!(pictures.take_outbox(), kitty::delete(old.id));
    let new = ready(load(&pictures, &key));
    assert_eq!((new.cols, new.rows), (6, 3));
    assert_ne!(new.id, old.id);
    assert_eq!(pictures.get(&file_key(dir.path(), "b.png")), Lookup::Ready(other));

    // Changed while it was being read: read once more.
    pictures.forget(&path);
    pictures.get(&key);
    let job = pictures.take_jobs(Instant::now()).remove(0);
    let Event::PictureDone(done) = job.run() else {
        panic!("not a picture");
    };
    write_image(&path, 90, 90, [0, 0, 255, 255]);
    pictures.forget(&path);
    pictures.done(*done);
    assert_eq!(pictures.get(&key), Lookup::Waiting);
    assert_eq!(pictures.run_jobs(), 1);
    assert_eq!(ready(pictures.get(&key)).cols, 9);

    // A file that was missing is looked for again; one outside the folders
    // given is read again.
    let missing = file_key(dir.path(), "later.png");
    assert!(matches!(load(&pictures, &missing), Lookup::Failed(_)));
    write_image(&dir.path().join("later.png"), 10, 10, [0, 0, 0, 255]);
    pictures.forget_failed();
    ready(load(&pictures, &missing));
    let real = gaviero_core::util::fs::canonicalize_simplified(dir.path()).unwrap();
    pictures.forget_outside(&[&real]);
    ready(pictures.get(&missing));
    pictures.forget_outside(&[&real.join("sub")]);
    assert_eq!(pictures.get(&missing), Lookup::Waiting);
}

#[test]
fn a_zoom_drops_every_picture() {
    let dir = tempfile::tempdir().unwrap();
    write_image(&dir.path().join("a.png"), 40, 40, [255, 0, 0, 255]);
    let pictures = Pictures::for_test(1, (10, 20));
    let key = file_key(dir.path(), "a.png");
    let old = ready(load(&pictures, &key));
    pictures.take_outbox();

    pictures.set_cell_px((10, 20));
    assert_eq!(pictures.epoch(), 0, "the same size changes nothing");
    // One picture is being made while the font changes.
    let late = file_key(dir.path(), "./a.png");
    pictures.get(&late);
    let job = pictures.take_jobs(Instant::now()).remove(0);
    pictures.set_cell_px((20, 40));
    assert_eq!(pictures.epoch(), 1);
    assert_eq!(pictures.take_outbox(), kitty::delete_range(65537, 131071));
    let Event::PictureDone(done) = job.run() else {
        panic!("not a picture");
    };
    pictures.done(*done);
    assert!(pictures.take_outbox().is_empty(), "made for the old size");

    let new = ready(load(&pictures, &key));
    assert_eq!((new.cols, new.rows), (2, 1));
    assert_ne!(new.id, old.id);

    assert_eq!(cell_px_of(100, 50, 1000, 1000), Some((10, 20)));
    assert_eq!(cell_px_of(100, 50, 0, 0), None);
    assert_eq!(cell_px_of(0, 0, 0, 0), None);
}

#[test]
fn a_file_outside_the_allowed_folders_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (inside, outside) = (dir.path().join("inside"), dir.path().join("outside"));
    std::fs::create_dir_all(inside.join("sub")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    write_image(&outside.join("a.png"), 10, 10, [0, 0, 0, 255]);
    write_image(&inside.join("b.png"), 10, 10, [0, 0, 0, 255]);
    let pictures = Pictures::for_test(0, (10, 20));
    let refused = |target: &str, base: &Path| {
        matches!(load(&pictures, &file_key(base, target)),
            Lookup::Failed(why) if why.contains("outside"))
    };

    assert!(refused("../outside/a.png", &inside));
    assert!(refused(&outside.join("a.png").to_string_lossy(), &inside));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.join("a.png"), inside.join("link.png")).unwrap();
        assert!(refused("link.png", &inside));
    }
    assert!(refused("../b.png", &inside.join("sub")));

    // An allowed folder makes the same files fine.
    pictures.set_allowed(vec![inside.clone()]);
    pictures.forget_failed();
    ready(load(&pictures, &file_key(&inside.join("sub"), "../b.png")));
    ready(load(&pictures, &file_key(&inside.join("sub"), "b.png")));
    assert!(refused("../outside/a.png", &inside));
}

#[test]
fn urls_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let pictures = Pictures::for_test(0, (10, 20));
    for target in [
        "https://example.com/a.png",
        "file:///etc/a.png",
        "data:image/png;base64,iVBORw0KGgo=",
    ] {
        let lookup = load(&pictures, &file_key(dir.path(), target));
        assert_eq!(lookup, Lookup::Failed("not a file".to_string()), "{target}");
    }
}

#[test]
fn transparent_images_get_a_white_background() {
    let dir = tempfile::tempdir().unwrap();
    let mut image = image::RgbaImage::from_pixel(4, 1, image::Rgba([0, 0, 0, 0]));
    image.put_pixel(1, 0, image::Rgba([0, 0, 0, 255]));
    image.put_pixel(2, 0, image::Rgba([0, 0, 0, 128]));
    image.save(dir.path().join("a.png")).unwrap();
    let pictures = Pictures::for_test(0, (10, 20));
    ready(load(&pictures, &file_key(dir.path(), "a.png")));
    let sent = sent_image(&pictures.take_outbox());
    let row: Vec<[u8; 4]> = (0..4).map(|x| sent.get_pixel(x, 0).0).collect();
    assert_eq!(row[0], [255, 255, 255, 255]);
    assert_eq!(row[1], [0, 0, 0, 255]);
    assert_eq!(row[2], [127, 127, 127, 255]);
}

#[test]
fn damaged_images_fail_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    write_image(&path("good.png"), 50, 50, [9, 9, 9, 255]);
    let good = std::fs::read(path("good.png")).unwrap();
    std::fs::write(path("truncated.png"), &good[..good.len() / 2]).unwrap();
    std::fs::write(path("empty.png"), b"").unwrap();
    std::fs::write(path("text.png"), b"not an image at all\n").unwrap();
    std::fs::write(path("named.jpg"), &good).unwrap();
    std::fs::write(path("notes.txt"), b"text").unwrap();
    let pictures = Pictures::for_test(0, (10, 20));
    for name in ["truncated.png", "empty.png", "text.png", "notes.txt", "gone.png"] {
        match load(&pictures, &file_key(dir.path(), name)) {
            Lookup::Failed(why) => assert!(!why.is_empty(), "{name}"),
            other => panic!("{name}: {other:?}"),
        }
    }
    // A PNG under the wrong name is read by its content.
    ready(load(&pictures, &file_key(dir.path(), "named.jpg")));
}

#[test]
fn an_image_fits_its_limits_and_is_never_enlarged() {
    let dir = tempfile::tempdir().unwrap();
    let pictures = Pictures::for_test(0, (10, 20));
    // (pixels, most cells) → (cells, pixels sent)
    for (i, (size, max, cells, pixels)) in [
        ((5, 5), (40, 20), (1, 1), (5, 5)),
        ((101, 41), (40, 20), (11, 3), (101, 41)),
        ((800, 400), (40, 20), (40, 10), (400, 200)),
        ((400, 1600), (40, 20), (10, 20), (100, 400)),
        ((4000, 10), (40, 20), (40, 1), (400, 1)),
        ((4000, 4), (400, 20), (297, 1), (2970, 3)),
    ]
    .into_iter()
    .enumerate()
    {
        let name = format!("{i}.png");
        write_image(&dir.path().join(&name), size.0, size.1, [1, 2, 3, 255]);
        let key = Key::File {
            target: name,
            base: Some(dir.path().to_path_buf()),
            latex: false,
            max,
        };
        let placed = ready(load(&pictures, &key));
        assert_eq!((placed.cols, placed.rows), cells, "{size:?} in {max:?}");
        let sent = sent_image(&pictures.take_outbox());
        assert_eq!(sent.dimensions(), pixels, "{size:?} in {max:?}");
    }
}

#[test]
fn a_picture_too_large_to_pass_on_is_sent_smaller() {
    // Noise, which no PNG makes smaller.
    let mut seed = 1u32;
    let noise = image::RgbImage::from_fn(200, 100, |_, _| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let [r, g, b, _] = seed.to_be_bytes();
        image::Rgb([r, g, b])
    });
    let whole = image_file::png_within(&noise, (200, 100), usize::MAX).unwrap();
    let half = image_file::png_within(&noise, (200, 100), whole.len() / 2).unwrap();
    assert!(half.len() <= whole.len() / 2);
    assert_eq!(image::load_from_memory(&half).unwrap().into_rgb8().dimensions(), (112, 56));
    image_file::png_within(&noise, (200, 100), 0).expect("never endless");
}

#[test]
fn ids_start_over_when_they_run_out() {
    let dir = tempfile::tempdir().unwrap();
    write_image(&dir.path().join("a.png"), 10, 10, [0, 0, 0, 255]);
    let pictures = Pictures::for_test(2, (10, 20));
    ready(load(&pictures, &file_key(dir.path(), "a.png")));
    pictures.take_outbox();
    pictures.inner.borrow_mut().next = 0xFFFF;
    let last = pictures.reserve(file_key(dir.path(), "last"), 1, 1);
    assert_eq!(last.id, 0x2FFFF);
    let first = pictures.reserve(file_key(dir.path(), "first"), 1, 1);
    assert_eq!(first.id, 0x20001);
    assert_eq!(pictures.epoch(), 1);
    assert_eq!(pictures.take_outbox(), kitty::delete_range(0x20001, 0x2FFFF));
}

/// A PDF file of empty pages, each with these entries: a `/MediaBox` at least.
pub(crate) fn pdf(pages: &[&str]) -> Vec<u8> {
    let kids: String = (0..pages.len()).map(|i| format!("{} 0 R ", i + 3)).collect();
    let mut objects = vec![
        "<</Type/Catalog/Pages 2 0 R>>".to_string(),
        format!("<</Type/Pages/Kids[{kids}]/Count {}>>", pages.len()),
    ];
    let page = |entries: &&str| format!("<</Type/Page/Parent 2 0 R/Resources<<>>{entries}>>");
    objects.extend(pages.iter().map(page));

    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for (i, object) in objects.iter().enumerate() {
        xref.push_str(&format!("{:010} 00000 n \n", out.len()));
        out.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let trailer = format!("trailer\n<</Size {}/Root 1 0 R>>\nstartxref\n{}\n%%EOF\n", objects.len() + 1, out.len());
    out.extend_from_slice(xref.as_bytes());
    out.extend_from_slice(trailer.as_bytes());
    out
}

#[test]
fn a_page_waits_until_its_size_settles() {
    let path = std::env::temp_dir().join("paper.pdf");
    let page = |cols| Key::Page { path: path.clone(), page: 1, cols };
    let pictures = Pictures::for_test(0, (10, 20));
    let start = Instant::now();
    let after = |ms| start + Duration::from_millis(ms);

    // Reserving its room loads nothing; painting a row of it does.
    let first = pictures.reserve(page(40), 40, 30);
    assert!(pictures.take_jobs(after(10_000)).is_empty());
    pictures.begin_frame();
    pictures.touch(first.id);
    assert!(pictures.take_jobs(start).is_empty());
    assert!(pictures.take_jobs(after(140)).is_empty());

    // The window's edge is dragged: the first width is not wanted any more.
    let second = pictures.reserve(page(41), 41, 31);
    pictures.begin_frame();
    pictures.touch(second.id);
    let jobs = pictures.take_jobs(after(10_000));
    let [Job::Picture(job)] = &jobs[..] else {
        panic!("{} jobs", jobs.len());
    };
    assert_eq!((&job.key, job.size), (&page(41), Some((41, 31))));
    assert!(pictures.take_jobs(after(20_000)).is_empty());

    // The same width in another shape: the file has changed.
    let third = pictures.reserve(page(41), 41, 60);
    assert_ne!(third.id, second.id);
    assert_eq!(pictures.reserve(page(41), 41, 60), third);

    // An image or an equation does not wait.
    pictures.get(&Key::Math { latex: "x".to_string(), max_cols: 40 });
    assert_eq!(pictures.take_jobs(start).len(), 1);
}

#[test]
fn the_pages_of_a_pdf_are_read_once_at_a_time() {
    let path = std::env::temp_dir().join("no-such-file.pdf");
    let pictures = Pictures::for_test(0, (10, 20));
    pictures.want_pdf(&path);
    pictures.want_pdf(&path);
    let mut jobs = pictures.take_jobs(Instant::now());
    assert_eq!(jobs.len(), 1);
    // It changes while it is being read: read again, but afterwards.
    pictures.want_pdf(&path);
    assert!(pictures.take_jobs(Instant::now()).is_empty());
    let Event::PdfPages { path: read, result } = jobs.remove(0).run() else {
        panic!("not the pages");
    };
    assert_eq!(read, path);
    assert!(result.is_err());
    pictures.pdf_read(&path);
    assert_eq!(pictures.take_jobs(Instant::now()).len(), 1);

    let off = Pictures::off();
    off.want_pdf(&path);
    assert!(off.take_jobs(Instant::now()).is_empty());
}

#[test]
fn a_pdf_figure_shows_its_first_page() {
    if !pdf::has_poppler() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, pages: &[&str]| std::fs::write(dir.path().join(name), pdf(pages)).unwrap();
    // 150 × 75 points are 200 × 100 pixels.
    write("plot.pdf", &["/MediaBox[0 0 150 75]", "/MediaBox[0 0 10 10]"]);
    write_image(&dir.path().join("plot.png"), 30, 30, [0, 0, 0, 255]);
    let pictures = Pictures::for_test(0, (10, 20));
    let key = |target: &str, max| Key::File {
        target: target.to_string(),
        base: Some(dir.path().to_path_buf()),
        latex: true,
        max,
    };
    // In LaTeX it goes before an image of the same name.
    for target in ["plot", "plot.pdf"] {
        let placed = ready(load(&pictures, &key(target, (40, 20))));
        assert_eq!((placed.cols, placed.rows), (20, 5), "{target}");
        let sent = sent_image(&pictures.take_outbox());
        let (w, h) = sent.dimensions();
        assert!(w.abs_diff(200) <= 1 && h.abs_diff(100) <= 1, "{w}x{h}");
        assert_eq!(sent.get_pixel(50, 50).0, [255; 4], "paper is white");
    }
    let small = ready(load(&pictures, &key("plot", (10, 20))));
    assert_eq!((small.cols, small.rows), (10, 3));

    std::fs::write(dir.path().join("broken.pdf"), "not a PDF").unwrap();
    assert!(matches!(load(&pictures, &key("broken", (40, 20))), Lookup::Failed(_)));
}

#[test]
fn a_crashing_job_only_fails_its_picture() {
    assert_eq!(guarded(|| -> Result<(), String> { panic!("in a decoder") }), Err("cannot be drawn".to_string()));
    assert!(!running_job());
}
