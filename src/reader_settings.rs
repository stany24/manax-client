//! How the reader lays the pages out, chosen in it and kept on this client only, in `reader.json` in the data folder.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use manax_library::dto::chapter::PageSizeDto;
use serde::{Deserialize, Serialize};

use crate::storage;

/// Heights over widths of the pages of a printed book, which auto reads right to left.
const BOOK_RATIOS: std::ops::RangeInclusive<f64> = 1.3..=1.7;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadingMode {
    #[default]
    Auto,
    PagedLeftToRight,
    PagedRightToLeft,
    PagedVertical,
    LongStrip,
    LongStripGaps,
}

impl ReadingMode {
    /// In the order the reader lists them.
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::PagedLeftToRight,
        Self::PagedRightToLeft,
        Self::PagedVertical,
        Self::LongStrip,
        Self::LongStripGaps,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0)
    }

    /// One page on screen at a time.
    pub fn is_paged(self) -> bool {
        matches!(
            self,
            Self::PagedLeftToRight | Self::PagedRightToLeft | Self::PagedVertical
        )
    }

    /// Whether two pages can be shown side by side.
    pub fn can_pair(self) -> bool {
        matches!(self, Self::PagedLeftToRight | Self::PagedRightToLeft)
    }

    /// The mode a chapter of these pages is shown in: auto goes by the median shape of the pages of a known size.
    pub fn resolve(self, sizes: &[PageSizeDto]) -> Self {
        if self != Self::Auto {
            return self;
        }
        let mut ratios: Vec<f64> = sizes
            .iter()
            .filter(|size| size.width > 0 && size.height > 0)
            .map(|size| f64::from(size.height) / f64::from(size.width))
            .collect();
        ratios.sort_by(f64::total_cmp);
        let middle = ratios.len() / 2;
        let median = match ratios.len() {
            0 => return Self::LongStrip,
            count if count % 2 == 0 => (ratios[middle - 1] + ratios[middle]) / 2.0,
            _ => ratios[middle],
        };
        if BOOK_RATIOS.contains(&median) {
            Self::PagedRightToLeft
        } else {
            Self::LongStrip
        }
    }
}

/// How a page of the paged modes fits the screen. Only `Screen` never enlarges it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PageFit {
    #[default]
    Screen,
    Width,
    Height,
}

impl PageFit {
    /// In the order the reader lists them.
    pub const ALL: [Self; 3] = [Self::Screen, Self::Width, Self::Height];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|fit| *fit == self).unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReaderSettings {
    pub default_mode: ReadingMode,
    /// The series with a mode of their own, by server: ids are only unique on one.
    series: BTreeMap<String, BTreeMap<i64, ReadingMode>>,
    /// Two pages side by side, in the modes that can.
    pub default_double: bool,
    /// As `series`.
    series_double: BTreeMap<String, BTreeMap<i64, bool>>,
    pub default_fit: PageFit,
    /// As `series`.
    series_fit: BTreeMap<String, BTreeMap<i64, PageFit>>,
}

impl ReaderSettings {
    pub fn serie_mode(&self, server: &str, serie_id: i64) -> Option<ReadingMode> {
        self.series.get(server)?.get(&serie_id).copied()
    }

    /// `None` follows the default.
    pub fn set_serie_mode(&mut self, server: &str, serie_id: i64, mode: Option<ReadingMode>) {
        let series = self.series.entry(server.into()).or_default();
        match mode {
            Some(mode) => series.insert(serie_id, mode),
            None => series.remove(&serie_id),
        };
    }

    pub fn mode_of(&self, server: &str, serie_id: i64) -> ReadingMode {
        self.serie_mode(server, serie_id).unwrap_or(self.default_mode)
    }

    pub fn serie_double(&self, server: &str, serie_id: i64) -> Option<bool> {
        self.series_double.get(server)?.get(&serie_id).copied()
    }

    /// `None` follows the default.
    pub fn set_serie_double(&mut self, server: &str, serie_id: i64, double: Option<bool>) {
        let series = self.series_double.entry(server.into()).or_default();
        match double {
            Some(double) => series.insert(serie_id, double),
            None => series.remove(&serie_id),
        };
    }

    pub fn double_of(&self, server: &str, serie_id: i64) -> bool {
        self.serie_double(server, serie_id).unwrap_or(self.default_double)
    }

    pub fn serie_fit(&self, server: &str, serie_id: i64) -> Option<PageFit> {
        self.series_fit.get(server)?.get(&serie_id).copied()
    }

    /// `None` follows the default.
    pub fn set_serie_fit(&mut self, server: &str, serie_id: i64, fit: Option<PageFit>) {
        let series = self.series_fit.entry(server.into()).or_default();
        match fit {
            Some(fit) => series.insert(serie_id, fit),
            None => series.remove(&serie_id),
        };
    }

    pub fn fit_of(&self, server: &str, serie_id: i64) -> PageFit {
        self.serie_fit(server, serie_id).unwrap_or(self.default_fit)
    }
}

pub fn file() -> PathBuf {
    storage::data_folder().join("reader.json")
}

/// The defaults when nothing was saved, or the file cannot be read.
pub fn load(file: &Path) -> ReaderSettings {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, "could not read the reader settings");
            }
            return ReaderSettings::default();
        }
    };
    serde_json::from_str(&text)
        .inspect_err(|error| tracing::warn!(%error, "could not read the reader settings"))
        .unwrap_or_default()
}

/// Written then renamed, so a crash does not leave half a file.
pub fn save(file: &Path, settings: &ReaderSettings) {
    let write = || -> std::io::Result<()> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let partial = file.with_extension("json.part");
        std::fs::write(&partial, serde_json::to_string_pretty(settings)?)?;
        std::fs::rename(partial, file)
    };
    if let Err(error) = write() {
        tracing::warn!(%error, "could not save the reader settings");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pages(sizes: &[(u32, u32)]) -> Vec<PageSizeDto> {
        sizes
            .iter()
            .map(|(width, height)| {
                serde_json::from_value(serde_json::json!({"width": width, "height": height})).unwrap()
            })
            .collect()
    }

    fn auto(sizes: &[(u32, u32)]) -> ReadingMode {
        ReadingMode::Auto.resolve(&pages(sizes))
    }

    #[test]
    fn auto_reads_book_pages_right_to_left() {
        use ReadingMode::{LongStrip, PagedRightToLeft};
        for (height, mode) in [
            (1290, LongStrip),
            (1300, PagedRightToLeft),
            (1700, PagedRightToLeft),
            (1710, LongStrip),
        ] {
            assert_eq!(auto(&[(1000, height)]), mode, "{height}");
        }
        // The median, so a wide spread or a long credits page changes nothing.
        assert_eq!(auto(&[(2000, 1400), (1000, 1500), (1000, 9000)]), PagedRightToLeft);
        // Between the two middle ones.
        assert_eq!(auto(&[(1000, 1000), (1000, 2000)]), PagedRightToLeft);
        // Pages of an unknown size do not count.
        assert_eq!(auto(&[(0, 0), (0, 0), (1000, 3000)]), LongStrip);
        assert_eq!(auto(&[(0, 0)]), LongStrip);
    }

    #[test]
    fn a_chosen_mode_ignores_the_pages() {
        let mode = ReadingMode::PagedVertical.resolve(&pages(&[(1000, 9000)]));
        assert_eq!(mode, ReadingMode::PagedVertical);
    }

    #[test]
    fn a_serie_overrides_the_default_on_its_server_alone() {
        let folder = storage::TestFolder::new();
        let file = folder.path().join("reader.json");
        assert_eq!(load(&file).mode_of("a", 1), ReadingMode::Auto);

        let mut settings = ReaderSettings {
            default_mode: ReadingMode::LongStrip,
            ..ReaderSettings::default()
        };
        settings.set_serie_mode("a", 1, Some(ReadingMode::PagedVertical));
        save(&file, &settings);
        let mut settings = load(&file);
        assert_eq!(settings.mode_of("a", 1), ReadingMode::PagedVertical);
        assert_eq!(settings.mode_of("b", 1), ReadingMode::LongStrip);
        assert_eq!(settings.mode_of("a", 2), ReadingMode::LongStrip);

        settings.set_serie_mode("a", 1, None);
        assert_eq!(settings.mode_of("a", 1), ReadingMode::LongStrip);
    }

    #[test]
    fn pages_fit_the_screen_until_chosen() {
        let folder = storage::TestFolder::new();
        let file = folder.path().join("reader.json");
        assert_eq!(load(&file).fit_of("a", 1), PageFit::Screen);

        let mut settings = ReaderSettings {
            default_fit: PageFit::Width,
            ..ReaderSettings::default()
        };
        settings.set_serie_fit("a", 1, Some(PageFit::Height));
        save(&file, &settings);
        let mut settings = load(&file);
        assert_eq!(settings.fit_of("a", 1), PageFit::Height);
        assert_eq!(settings.fit_of("b", 1), PageFit::Width);

        settings.set_serie_fit("a", 1, None);
        assert_eq!(settings.fit_of("a", 1), PageFit::Width);
    }

    #[test]
    fn double_page_is_off_until_chosen() {
        let folder = storage::TestFolder::new();
        let file = folder.path().join("reader.json");
        assert!(!load(&file).double_of("a", 1));

        let mut settings = ReaderSettings {
            default_double: true,
            ..ReaderSettings::default()
        };
        settings.set_serie_double("a", 1, Some(false));
        save(&file, &settings);
        let mut settings = load(&file);
        assert!(!settings.double_of("a", 1));
        assert!(settings.double_of("b", 1));

        settings.set_serie_double("a", 1, None);
        assert!(settings.double_of("a", 1));
    }
}
