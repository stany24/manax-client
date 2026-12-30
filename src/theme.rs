//! The theme of the "Ink" style ([ui/theme.slint](../ui/theme.slint)): dark, light or the system's, and an accent the
//! user picks, kept in `appearance.json` in the data folder. The colours of both schemes are worked out here from the
//! accent, so that every text drawn with it stays readable (WCAG contrast of 4.5), and handed to the `Theme` global.
//! The std widgets left (scroll views, lists) take their colours from `Palette`, whose scheme is kept in step.

use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::editor::parse_color;
use crate::local_settings::Stored;
use crate::{AppWindow, CardMetrics, Theme, ThemeColors, ThemeMode};

/// The least contrast between a text and what is behind it (WCAG AA, normal text).
const READABLE: f64 = 4.5;

/// The widths a serie preview can be given, in logical pixels.
const PREVIEW_WIDTHS: (u16, u16) = (100, 260);

/// The most lines the title of a serie preview can be given.
const PREVIEW_TITLE_LINES: (u8, u8) = (1, 5);

/// The accents the settings offer, the first by default; any other colour can be typed.
pub const ACCENTS: [[u8; 3]; 8] = [
    [0xE5, 0x48, 0x4D],
    [0xF7, 0x6B, 0x15],
    [0xFF, 0xB2, 0x24],
    [0x30, 0xA4, 0x6C],
    [0x12, 0xA5, 0x94],
    [0x3E, 0x8E, 0xF7],
    [0x8E, 0x4E, 0xC6],
    [0xD6, 0x40, 0x9F],
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Appearance {
    pub mode: Mode,
    /// Red, green and blue.
    pub accent: [u8; 3],
    /// Of a serie preview, in logical pixels.
    pub preview_width: u16,
    /// Whether a serie preview shows the number of chapters.
    pub preview_chapter_count: bool,
    /// Whether the title of a serie preview is written over its cover rather than below.
    pub preview_title_over_cover: bool,
    /// The most lines the title of a serie preview wraps to.
    pub preview_title_lines: u8,
    /// The code of the language picked; none follows the one of the OS.
    pub language: Option<String>,
    /// Whether the serie page lists the chapters from the last one, rather than from the first.
    pub chapters_newest_first: bool,
    /// Whether the libraries share one search, filter and order, and the categories another, rather than having one each.
    pub shared_filters: bool,
    /// The value of the highest age rating the home page shows, not its id: it outlives a deleted rating.
    pub home_max_age_rating: Option<i32>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            mode: Mode::System,
            accent: ACCENTS[0],
            preview_width: 130,
            preview_chapter_count: true,
            preview_title_over_cover: false,
            preview_title_lines: 2,
            language: None,
            chapters_newest_first: true,
            shared_filters: true,
            home_max_age_rating: None,
        }
    }
}

/// A colour with its channels from 0 to 255, kept unrounded while it is worked on.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rgb([f64; 3]);

impl Rgb {
    const WHITE: Self = Self::hex(0xFFFFFF);
    const BLACK: Self = Self::hex(0x000000);

    const fn hex(value: u32) -> Self {
        Self([
            ((value >> 16) & 0xFF) as f64,
            ((value >> 8) & 0xFF) as f64,
            (value & 0xFF) as f64,
        ])
    }

    fn from_bytes(bytes: [u8; 3]) -> Self {
        Self(bytes.map(f64::from))
    }

    /// `self` moved towards `other` by `amount`, from 0 (`self`) to 1 (`other`).
    fn mix(self, other: Self, amount: f64) -> Self {
        Self(std::array::from_fn(|i| self.0[i] + (other.0[i] - self.0[i]) * amount))
    }

    /// The relative luminance of WCAG 2.
    fn luminance(self) -> f64 {
        let [r, g, b] = self.0.map(|channel| {
            let channel = channel / 255.0;
            if channel <= 0.03928 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(self, other: Self) -> f64 {
        let (a, b) = (self.luminance(), other.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// `self`, moved towards `towards` by steps of 5 % until it is readable over `behind`. Black or white as
    /// `towards` always gets there.
    fn readable_over(self, behind: Self, towards: Self) -> Self {
        (0..=20)
            .map(|step| self.mix(towards, f64::from(step) / 20.0))
            .find(|colour| colour.contrast(behind) >= READABLE)
            .unwrap_or(towards)
    }

    fn color(self) -> slint::Color {
        let [r, g, b] = self.0.map(|channel| channel.round().clamp(0.0, 255.0) as u8);
        slint::Color::from_rgb_u8(r, g, b)
    }
}

/// The colours of a scheme that do not depend on the accent.
struct Base {
    background: Rgb,
    sidebar: Rgb,
    surface: Rgb,
    control: Rgb,
    field: Rgb,
    field_border: Rgb,
    border: Rgb,
    foreground: Rgb,
    secondary: Rgb,
    muted: Rgb,
    track: Rgb,
    danger: Rgb,
    warning: Rgb,
    success: Rgb,
    /// How much of the accent tints `accent-soft`.
    soft: f64,
}

const DARK: Base = Base {
    background: Rgb::hex(0x0E0F11),
    sidebar: Rgb::hex(0x131418),
    surface: Rgb::hex(0x16181C),
    control: Rgb::hex(0x1D1F24),
    field: Rgb::hex(0x17191D),
    field_border: Rgb::hex(0x2A2D33),
    border: Rgb::hex(0x22252B),
    foreground: Rgb::hex(0xE8E6E3),
    secondary: Rgb::hex(0xC9CBCF),
    muted: Rgb::hex(0x8A8E96),
    track: Rgb::hex(0x2A2D33),
    danger: Rgb::hex(0xFF7B7F),
    warning: Rgb::hex(0xF0B03F),
    success: Rgb::hex(0x4CC38A),
    soft: 0.16,
};

const LIGHT: Base = Base {
    background: Rgb::hex(0xF7F7F8),
    sidebar: Rgb::hex(0xFFFFFF),
    surface: Rgb::hex(0xFFFFFF),
    control: Rgb::hex(0xEEEFF2),
    field: Rgb::hex(0xFFFFFF),
    field_border: Rgb::hex(0xD9DBE0),
    border: Rgb::hex(0xE3E4E8),
    foreground: Rgb::hex(0x16171A),
    secondary: Rgb::hex(0x33363C),
    muted: Rgb::hex(0x5E636B),
    track: Rgb::hex(0xE3E4E8),
    danger: Rgb::hex(0xB81D2C),
    warning: Rgb::hex(0x855100),
    success: Rgb::hex(0x146C43),
    soft: 0.12,
};

/// The text over a light accent fill, in both schemes.
const ON_LIGHT_FILL: Rgb = Rgb::hex(0x111214);

/// The colours of the accent in one scheme.
#[derive(Clone, Copy, Debug, PartialEq)]
struct AccentColors {
    accent: Rgb,
    fill: Rgb,
    on_fill: Rgb,
    soft: Rgb,
    soft_text: Rgb,
}

fn accent_colors(base: &Base, dark: bool, accent: Rgb) -> AccentColors {
    let stronger = if dark { Rgb::WHITE } else { Rgb::BLACK };
    // White text over the fill where the accent is dark enough to take it with a little darkening, else dark text; the
    // fill itself is darkened or lightened if needed.
    let on_fill = if accent.contrast(Rgb::WHITE) >= 3.0 {
        Rgb::WHITE
    } else {
        ON_LIGHT_FILL
    };
    let fill_towards = if on_fill == Rgb::WHITE { Rgb::BLACK } else { Rgb::WHITE };
    let soft = base.background.mix(accent, base.soft);
    AccentColors {
        accent: accent.readable_over(base.background, stronger),
        fill: accent.readable_over(on_fill, fill_towards),
        on_fill,
        soft,
        soft_text: accent.readable_over(soft, stronger),
    }
}

fn scheme(dark: bool, accent: [u8; 3]) -> ThemeColors {
    let base = if dark { &DARK } else { &LIGHT };
    let colors = accent_colors(base, dark, Rgb::from_bytes(accent));
    ThemeColors {
        background: base.background.color(),
        sidebar: base.sidebar.color(),
        surface: base.surface.color(),
        control: base.control.color(),
        field: base.field.color(),
        field_border: base.field_border.color(),
        border: base.border.color(),
        foreground: base.foreground.color(),
        secondary: base.secondary.color(),
        muted: base.muted.color(),
        track: base.track.color(),
        accent: colors.accent.color(),
        accent_fill: colors.fill.color(),
        on_accent: colors.on_fill.color(),
        accent_soft: colors.soft.color(),
        accent_soft_text: colors.soft_text.color(),
        danger: base.danger.color(),
        warning: base.warning.color(),
        success: base.success.color(),
    }
}

/// Hands the appearance to the `Theme` global; both schemes, so a change of the system's needs nothing here.
pub fn apply(window: &AppWindow, appearance: &Appearance) {
    let theme = window.global::<Theme>();
    theme.invoke_use_mode(match appearance.mode {
        Mode::System => ThemeMode::System,
        Mode::Dark => ThemeMode::Dark,
        Mode::Light => ThemeMode::Light,
    });
    set_accent(&theme, appearance.accent);
    set_preview_width(window, appearance.preview_width);
    let cards = window.global::<CardMetrics>();
    cards.set_show_chapter_count(appearance.preview_chapter_count);
    cards.set_title_over_cover(appearance.preview_title_over_cover);
    cards.set_title_lines(i32::from(clamp_title_lines(appearance.preview_title_lines.into())));
}

fn clamp_title_lines(lines: i32) -> u8 {
    u8::try_from(lines.clamp(PREVIEW_TITLE_LINES.0.into(), PREVIEW_TITLE_LINES.1.into()))
        .unwrap_or(PREVIEW_TITLE_LINES.1)
}

fn set_preview_width(window: &AppWindow, width: u16) {
    let width = width.clamp(PREVIEW_WIDTHS.0, PREVIEW_WIDTHS.1);
    window.global::<CardMetrics>().set_preferred_width(f32::from(width));
}

fn set_accent(theme: &Theme, accent: [u8; 3]) {
    let [red, green, blue] = accent;
    theme.set_accent(slint::Color::from_rgb_u8(red, green, blue));
    theme.set_accent_hex(format!("#{red:02X}{green:02X}{blue:02X}").into());
    theme.set_dark_colors(scheme(true, accent));
    theme.set_light_colors(scheme(false, accent));
}

/// Applies the saved appearance, and saves the mode, the accent and the serie preview choices each time the user makes
/// one.
pub fn attach(window: &AppWindow, appearance: &Stored<Appearance>) {
    apply(window, &appearance.get());
    let theme = window.global::<Theme>();
    let accents: Vec<slint::Color> = ACCENTS
        .iter()
        .map(|&[red, green, blue]| slint::Color::from_rgb_u8(red, green, blue))
        .collect();
    theme.set_accents(ModelRc::new(VecModel::from(accents)));

    let (weak, stored) = (window.as_weak(), appearance.clone());
    theme.on_accent_chosen(move |color, keep| {
        let Some(window) = weak.upgrade() else { return };
        let accent = [color.red(), color.green(), color.blue()];
        set_accent(&window.global::<Theme>(), accent);
        if keep {
            stored.change(|appearance| appearance.accent = accent);
        }
    });
    let (weak, stored) = (window.as_weak(), appearance.clone());
    theme.on_accent_typed(move |hex| {
        let Some(window) = weak.upgrade() else { return };
        // What is not a colour leaves the accent as it is.
        if let Some(accent) = parse_color(&hex) {
            set_accent(&window.global::<Theme>(), accent);
            stored.change(|appearance| appearance.accent = accent);
        }
    });
    let (weak, stored) = (window.as_weak(), appearance.clone());
    window.global::<CardMetrics>().on_width_chosen(move |width| {
        let Some(window) = weak.upgrade() else { return };
        let width =
            u16::try_from(width.clamp(PREVIEW_WIDTHS.0.into(), PREVIEW_WIDTHS.1.into())).unwrap_or(PREVIEW_WIDTHS.1);
        set_preview_width(&window, width);
        stored.change(|appearance| appearance.preview_width = width);
    });
    let (weak, stored) = (window.as_weak(), appearance.clone());
    window.global::<CardMetrics>().on_display_chosen(move || {
        let Some(window) = weak.upgrade() else { return };
        let cards = window.global::<CardMetrics>();
        let lines = clamp_title_lines(cards.get_title_lines());
        cards.set_title_lines(lines.into());
        stored.change(|appearance| {
            appearance.preview_chapter_count = cards.get_show_chapter_count();
            appearance.preview_title_over_cover = cards.get_title_over_cover();
            appearance.preview_title_lines = lines;
        });
    });
    let stored = appearance.clone();
    theme.on_mode_chosen(move |mode| {
        let mode = match mode {
            ThemeMode::System => Mode::System,
            ThemeMode::Dark => Mode::Dark,
            ThemeMode::Light => Mode::Light,
        };
        stored.change(|appearance| appearance.mode = mode);
    });
}

#[cfg(test)]
mod tests {
    use super::{ACCENTS, Appearance, Base, DARK, LIGHT, Mode, READABLE, Rgb, accent_colors};

    /// The presets, then hues all around at three lightnesses: pale, vivid and dark.
    fn accents() -> Vec<Rgb> {
        let mut accents: Vec<Rgb> = ACCENTS.iter().map(|&bytes| Rgb::from_bytes(bytes)).collect();
        for hue in (0..360).step_by(15) {
            let h = f64::from(hue) / 60.0;
            let x = 1.0 - (h % 2.0 - 1.0).abs();
            let [r, g, b] = match h as u32 {
                0 => [1.0, x, 0.0],
                1 => [x, 1.0, 0.0],
                2 => [0.0, 1.0, x],
                3 => [0.0, x, 1.0],
                4 => [x, 0.0, 1.0],
                _ => [1.0, 0.0, x],
            };
            let vivid = Rgb([r * 255.0, g * 255.0, b * 255.0]);
            accents.extend([vivid, vivid.mix(Rgb::WHITE, 0.7), vivid.mix(Rgb::BLACK, 0.7)]);
        }
        accents.extend([Rgb::WHITE, Rgb::BLACK, Rgb::hex(0x808080)]);
        accents
    }

    #[test]
    fn contrast_follows_wcag() {
        assert!((Rgb::WHITE.contrast(Rgb::BLACK) - 21.0).abs() < 1e-9);
        assert!((Rgb::hex(0x777777).contrast(Rgb::WHITE) - 4.48).abs() < 0.01);
    }

    #[test]
    fn texts_of_each_scheme_are_readable() {
        for base in [&DARK, &LIGHT] {
            let Base {
                background,
                sidebar,
                surface,
                field,
                control,
                ..
            } = *base;
            for behind in [background, sidebar, surface, field, control] {
                for text in [base.foreground, base.secondary, base.muted] {
                    assert!(text.contrast(behind) >= READABLE, "{text:?} over {behind:?}");
                }
            }
        }
    }

    #[test]
    fn meanings_are_readable_in_each_scheme() {
        for base in [&DARK, &LIGHT] {
            for behind in [base.background, base.sidebar, base.surface, base.field, base.control] {
                for meaning in [base.danger, base.warning, base.success] {
                    assert!(meaning.contrast(behind) >= READABLE, "{meaning:?} over {behind:?}");
                }
            }
        }
    }

    #[test]
    fn any_accent_gives_readable_texts() {
        for (base, dark) in [(&DARK, true), (&LIGHT, false)] {
            for accent in accents() {
                let colors = accent_colors(base, dark, accent);
                assert!(
                    colors.accent.contrast(base.background) >= READABLE,
                    "{accent:?} as text, dark {dark}"
                );
                assert!(
                    colors.on_fill.contrast(colors.fill) >= READABLE,
                    "{accent:?} as fill, dark {dark}"
                );
                assert!(
                    colors.soft_text.contrast(colors.soft) >= READABLE,
                    "{accent:?} soft, dark {dark}"
                );
            }
        }
    }

    #[test]
    fn a_readable_accent_is_kept_as_is() {
        let blue = Rgb::hex(0x3E8EF7);
        assert_eq!(accent_colors(&DARK, true, blue).accent, blue);
    }

    #[test]
    fn missing_fields_are_the_defaults() {
        let appearance: Appearance = serde_json::from_str(r#"{"mode": "Dark"}"#).unwrap();
        assert_eq!(appearance.mode, Mode::Dark);
        assert_eq!(appearance.accent, ACCENTS[0]);
        assert_eq!(appearance.language, None);
        assert!(appearance.chapters_newest_first);
        assert!(appearance.shared_filters);
        assert_eq!(appearance.home_max_age_rating, None);

        let appearance = Appearance {
            mode: Mode::Light,
            accent: [1, 2, 3],
            preview_width: 200,
            preview_chapter_count: false,
            preview_title_over_cover: true,
            preview_title_lines: 3,
            language: Some("fr".into()),
            chapters_newest_first: false,
            shared_filters: false,
            home_max_age_rating: Some(12),
        };
        let text = serde_json::to_string(&appearance).unwrap();
        assert_eq!(serde_json::from_str::<Appearance>(&text).unwrap(), appearance);
    }
}
