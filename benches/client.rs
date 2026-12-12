//! `cargo bench`: images, archives, the auto cleanup, the image editor and the filter of a library.
//!
//! The client is a binary only, so the modules measured are compiled into the bench from their sources.

// Cargo builds benches with `cfg(test)`: the imports of the modules' tests are left unused.
#![allow(dead_code, unused_imports)]

#[path = "../src/archives.rs"]
mod archives;
#[path = "../src/chapters.rs"]
mod chapters;
#[path = "../src/cleanup.rs"]
mod cleanup;
#[path = "../src/collate.rs"]
mod collate;
#[path = "../src/editable.rs"]
mod editable;
#[path = "../src/fetch.rs"]
mod fetch;
#[path = "../src/files.rs"]
mod files;
#[path = "../src/filter.rs"]
mod filter;
#[path = "../src/images.rs"]
mod images;
#[path = "../src/pictures.rs"]
mod pictures;
#[path = "../src/prepare.rs"]
mod prepare;
#[path = "../src/storage.rs"]
mod storage;
#[path = "../src/upload_settings.rs"]
mod upload_settings;

use std::fs;
use std::hint::black_box;
use std::io::{Cursor, Write};
use std::path::Path;
use std::rc::Rc;

use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use image::{DynamicImage, Rgb, RgbImage};
use manax_library::chrono::{TimeDelta, TimeZone, Utc};
use manax_library::dto::serie::{AlternativeTitleDto, SerieDto, Status};
use manax_library::dto::setting::{ImageFormat, SettingsDataDto};
use tempfile::TempDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Gradients and grain: a flat colour would be decoded and encoded far faster than a real page.
fn picture(width: u32, height: u32) -> DynamicImage {
    DynamicImage::ImageRgb8(RgbImage::from_fn(width, height, |x, y| {
        let grain = x.wrapping_mul(2_654_435_761).wrapping_add(y.wrapping_mul(40_503)) >> 27;
        let shade = ((x + y) * 223 / (width + height) + grain) as u8;
        Rgb([shade, shade.wrapping_add((y % 64) as u8), shade])
    }))
}

fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
    pictures::encode(&picture(width, height), format, 94).unwrap()
}

fn cbz(pages: usize, page: &[u8], extension: &str) -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let stored = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for number in 0..pages {
        writer.start_file(format!("{number}.{extension}"), stored).unwrap();
        writer.write_all(page).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// What the reader and the grids do for every image shown.
fn display(criterion: &mut Criterion) {
    let page = encoded(800, 1150, ImageFormat::Webp);
    let poster = encoded(800, 1200, ImageFormat::Webp);
    criterion.bench_function("display/decode a page at full width", |bencher| {
        bencher.iter(|| images::decode_to_width(black_box(&page), 800).unwrap())
    });
    criterion.bench_function("display/decode a page shrunk", |bencher| {
        bencher.iter(|| images::decode_to_width(black_box(&page), 600).unwrap())
    });
    criterion.bench_function("display/decode a poster for the grid", |bencher| {
        bencher.iter(|| images::decode_to_cover(black_box(&poster), 200, 300).unwrap())
    });
}

/// What an image goes through before it is sent.
fn conversion(criterion: &mut Criterion) {
    let page = picture(800, 1150);
    let wide = encoded(1600, 2300, ImageFormat::Jpeg);
    let wide_picture = picture(1600, 2300);
    let mut group = criterion.benchmark_group("conversion");
    group.sample_size(20);
    group.bench_function("decode a JPEG page", |bencher| {
        bencher.iter(|| pictures::decode_bytes(black_box(&wide)).unwrap())
    });
    group.bench_function("resize a page to 800", |bencher| {
        bencher.iter_batched(
            || wide_picture.clone(),
            |image| cleanup::resize(image, 800).unwrap(),
            BatchSize::LargeInput,
        )
    });
    for format in [ImageFormat::Webp, ImageFormat::Jpeg, ImageFormat::Png] {
        group.bench_function(format!("encode a page as {}", format.extension()), |bencher| {
            bencher.iter(|| pictures::encode(black_box(&page), format, 94).unwrap())
        });
    }

    group.sample_size(10);
    let settings = SettingsDataDto::default();
    let to_convert = cbz(5, &wide, "jpg");
    group.bench_function("prepare a chapter of 5 pages to convert", |bencher| {
        bencher.iter(|| prepare::fit_chapter(black_box(&to_convert), &settings).unwrap())
    });
    let fitting = cbz(200, &encoded(800, 1150, ImageFormat::Webp), "webp");
    group.bench_function("prepare a chapter of 200 pages that fit", |bencher| {
        bencher.iter(|| prepare::fit_chapter(black_box(&fitting), &settings).unwrap())
    });
    group.finish();
}

/// A chapter folder of `pages` copies of `page` in `processing`.
fn chapter_folder(processing: &Path, pages: usize, page: &[u8], extension: &str) {
    let chapter = processing.join("Serie").join("Chapter 1");
    fs::create_dir_all(&chapter).unwrap();
    for number in 0..pages {
        fs::write(chapter.join(format!("{number:03}.{extension}")), page).unwrap();
    }
}

fn folders(criterion: &mut Criterion) {
    let page = encoded(800, 1150, ImageFormat::Webp);
    let mut group = criterion.benchmark_group("folders");
    group.sample_size(10);

    let directory = TempDir::new().unwrap();
    chapter_folder(directory.path(), 200, &page, "webp");
    group.bench_function("compress a chapter of 200 pages", |bencher| {
        bencher.iter(|| archives::compress(black_box(directory.path())).unwrap())
    });

    let archive = cbz(200, &page, "webp");
    group.bench_function("extract a chapter of 200 pages", |bencher| {
        bencher.iter_batched(
            || {
                let directory = TempDir::new().unwrap();
                let file = directory.path().join("1.cbz");
                fs::write(&file, &archive).unwrap();
                (directory, file)
            },
            // The folder is returned so that removing it is not measured.
            |(directory, file)| {
                assert!(archives::extract_in_place(&file).is_ok());
                directory
            },
            BatchSize::PerIteration,
        )
    });

    let source = encoded(1600, 2300, ImageFormat::Png);
    group.bench_function("clean up 16 pages", |bencher| {
        bencher.iter_batched(
            || {
                let directory = TempDir::new().unwrap();
                chapter_folder(directory.path(), 16, &source, "png");
                let options = cleanup::Options {
                    processing: directory.path().to_owned(),
                    settings: SettingsDataDto::default(),
                    small_image_height: 0,
                    formats_to_delete: Vec::new(),
                };
                (directory, options)
            },
            |(directory, options)| {
                cleanup::clean(&options, |event| {
                    assert!(!matches!(event, cleanup::Event::Error(_)), "{event:?}");
                });
                directory
            },
            BatchSize::PerIteration,
        )
    });
    group.finish();
}

fn editor(criterion: &mut Criterion) {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("page.png");
    fs::write(&path, encoded(1600, 2300, ImageFormat::Png)).unwrap();
    let tip = editable::Tip {
        shape: upload_settings::BrushShape::Circle,
        width: 40,
        height: 40,
    };
    let area = editable::Area {
        x: 100,
        y: 100,
        width: 1400,
        height: 2000,
    };

    let mut group = criterion.benchmark_group("editor");
    group.sample_size(20);
    group.bench_function("load a page", |bencher| {
        bencher.iter(|| editable::EditableImage::load(black_box(&path)).unwrap())
    });
    let mut image = editable::EditableImage::load(&path).unwrap();
    // Black and white in turn: a stroke over its own colour changes nothing.
    let mut color = [0; 3];
    group.bench_function("draw a stroke across the page", |bencher| {
        bencher.iter(|| {
            color = color.map(|channel: u8| 255 - channel);
            image.begin_edit();
            image
                .draw_line(black_box((0, 0)), black_box((1599, 2299)), tip, color)
                .unwrap()
        })
    });
    group.bench_function("crop and undo", |bencher| {
        bencher.iter(|| {
            assert!(image.crop(black_box(area)));
            assert!(image.undo());
        })
    });
    group.finish();
}

fn serie(id: i64) -> Rc<SerieDto> {
    let date = Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap() + TimeDelta::minutes(id % 977);
    Rc::new(SerieDto {
        id,
        persons: Vec::new(),
        tag_ids: (0..5).map(|offset| (id + offset) % 30).collect(),
        library_id: Some(1),
        // Mixed up, so that sorting has work to do.
        title: format!("Série number {}", (id * 7919) % 5000),
        description: String::new(),
        status: Status::Ongoing,
        creation: date,
        last_modification: date,
        age_rating_id: None,
        is_age_rating_manual: false,
        alternative_titles: vec![AlternativeTitleDto {
            id,
            name: format!("Other name of {id}"),
            language: "en".to_owned(),
        }],
        relations: Vec::new(),
        similar_serie_ids: Vec::new(),
        chapter_count: (id % 200) as i32,
    })
}

/// Applied at each key typed in the search box.
fn filtering(criterion: &mut Criterion) {
    let series: Vec<_> = (0..5000).map(serie).collect();
    let all = filter::Filter::default();
    let mut searched = filter::Filter::default();
    searched.search = "number 1".to_owned();
    searched.cycle_tag(1);

    for (name, filter) in [
        ("sort 5000 series by name", &all),
        ("search and filter 5000 series", &searched),
    ] {
        criterion.bench_function(&format!("filter/{name}"), |bencher| {
            bencher.iter_batched(
                || series.clone(),
                |series| filter.apply(black_box(series)),
                BatchSize::SmallInput,
            )
        });
    }
}

criterion_group!(benches, display, conversion, folders, editor, filtering);
criterion_main!(benches);
