//! How the reader lays the pages out, chosen in it and kept on this client only, in `reader.json` in the data folder.

use std::collections::BTreeMap;

use manax_library::reading::ReadingMode;
use serde::{Deserialize, Serialize};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serie_overrides_the_default_on_its_server_alone() {
        assert_eq!(ReaderSettings::default().mode_of("a", 1), ReadingMode::Auto);

        let mut settings = ReaderSettings {
            default_mode: ReadingMode::LongStrip,
            ..ReaderSettings::default()
        };
        settings.set_serie_mode("a", 1, Some(ReadingMode::PagedVertical));
        assert_eq!(settings.mode_of("a", 1), ReadingMode::PagedVertical);
        assert_eq!(settings.mode_of("b", 1), ReadingMode::LongStrip);
        assert_eq!(settings.mode_of("a", 2), ReadingMode::LongStrip);

        settings.set_serie_mode("a", 1, None);
        assert_eq!(settings.mode_of("a", 1), ReadingMode::LongStrip);
    }

    #[test]
    fn pages_fit_the_screen_until_chosen() {
        assert_eq!(ReaderSettings::default().fit_of("a", 1), PageFit::Screen);

        let mut settings = ReaderSettings {
            default_fit: PageFit::Width,
            ..ReaderSettings::default()
        };
        settings.set_serie_fit("a", 1, Some(PageFit::Height));
        assert_eq!(settings.fit_of("a", 1), PageFit::Height);
        assert_eq!(settings.fit_of("b", 1), PageFit::Width);

        settings.set_serie_fit("a", 1, None);
        assert_eq!(settings.fit_of("a", 1), PageFit::Width);
    }

    #[test]
    fn double_page_is_off_until_chosen() {
        assert!(!ReaderSettings::default().double_of("a", 1));

        let mut settings = ReaderSettings {
            default_double: true,
            ..ReaderSettings::default()
        };
        settings.set_serie_double("a", 1, Some(false));
        assert!(!settings.double_of("a", 1));
        assert!(settings.double_of("b", 1));

        settings.set_serie_double("a", 1, None);
        assert!(settings.double_of("a", 1));
    }
}
