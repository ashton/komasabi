//! Runs panel detection on page images and saves a copy of each with its
//! panels outlined and numbered by colour (red first, then orange, yellow…),
//! to check the detector on real pages.
//!
//! ```sh
//! cargo run --release -p komasabi-reader --example panels -- [--rtl] [--out <dir>] <image>...
//! ```

use std::path::PathBuf;
use std::time::Instant;

use image::{Rgb, RgbImage};
use komasabi_reader::panels::{Panel, ReadingDirection, detect_panels};

/// Reading order as a rainbow, so the order shows without drawing digits.
const COLOURS: [[u8; 3]; 7] = [
    [230, 30, 30],
    [240, 140, 0],
    [220, 200, 0],
    [30, 180, 30],
    [0, 170, 220],
    [40, 60, 230],
    [170, 40, 210],
];

fn main() {
    let mut direction = ReadingDirection::LeftToRight;
    let mut out = PathBuf::from(".");
    let mut images = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--rtl" => direction = ReadingDirection::RightToLeft,
            "--out" => out = args.next().expect("--out needs a directory").into(),
            _ => images.push(PathBuf::from(arg)),
        }
    }
    if images.is_empty() {
        eprintln!("usage: panels [--rtl] [--out <dir>] <image>...");
        std::process::exit(2);
    }
    std::fs::create_dir_all(&out).expect("create output directory");

    for path in images {
        // Sniff the format: Komasabi's page cache names every page `.img`.
        let decoded = image::ImageReader::open(&path)
            .and_then(|reader| reader.with_guessed_format())
            .map_err(image::ImageError::from)
            .and_then(|reader| reader.decode());
        let page = match decoded {
            Ok(page) => page,
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                continue;
            }
        };
        let started = Instant::now();
        let panels = detect_panels(&page, direction);
        let elapsed = started.elapsed();

        let mut canvas = page.to_rgb8();
        let thickness = (canvas.width().max(canvas.height()) / 300).max(2);
        for (i, panel) in panels.iter().enumerate() {
            outline(
                &mut canvas,
                panel,
                Rgb(COLOURS[i % COLOURS.len()]),
                thickness,
            );
        }
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        let target = out.join(format!("{name}.panels.png"));
        canvas.save(&target).expect("save annotated page");
        println!(
            "{}: {} panel(s) in {elapsed:.1?} -> {}",
            path.display(),
            panels.len(),
            target.display()
        );
        for panel in &panels {
            println!("  {panel:?}");
        }
    }
}

fn outline(canvas: &mut RgbImage, p: &Panel, colour: Rgb<u8>, thickness: u32) {
    let (x1, y1) = (p.x + p.width, p.y + p.height);
    for y in p.y..y1 {
        for x in p.x..x1 {
            let edge = x < p.x + thickness
                || x + thickness >= x1
                || y < p.y + thickness
                || y + thickness >= y1;
            if edge {
                canvas.put_pixel(x, y, colour);
            }
        }
    }
}
