//! App theming on SUI's built-in presets.
//!
//! Each appearance choice selects a stock [`DefaultTheme`] preset: **Light**, **Dark**, and
//! **Void** (true black for OLED: borders instead of shadows). **System** follows the operating
//! system's light or dark preference, and is dark where the platform reports none.
//!
//! Three preferences are applied on top, each through SUI's own theme derivation so every
//! dependent token stays coherent ([`ThemePreferences`]): the reading text scale multiplies the
//! type ramp, the accent replaces the preset's primary color with one of its decorative hues, and
//! the density steps every control size down one notch.
//! Widgets and custom paint read colors, metrics and type directly from the resolved theme's
//! token layers (`surfaces`, `palette`, `decorative`, `metrics`, `text`).

use crate::system_appearance::SystemAppearance;
use sui::{Color, ControlSize, DecorativeHue, DefaultTheme, FontWeight, TextStyle, ThemeTextToken};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppThemeMode {
    Light,
    Dark,
    /// True black for OLED: elevation is drawn with borders, never shadows.
    Void,
    #[default]
    System,
}

impl AppThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            AppThemeMode::Light => "Light",
            AppThemeMode::Dark => "Dark",
            AppThemeMode::Void => "Void",
            AppThemeMode::System => "System",
        }
    }

    pub fn next(self) -> Self {
        match self {
            AppThemeMode::Light => AppThemeMode::Dark,
            AppThemeMode::Dark => AppThemeMode::Void,
            AppThemeMode::Void => AppThemeMode::System,
            AppThemeMode::System => AppThemeMode::Light,
        }
    }

    /// The mode to draw. **System** becomes the operating system's preference; it stays
    /// **System**, which draws dark, where the platform reports none.
    pub fn resolved(self, system: Option<SystemAppearance>) -> Self {
        match (self, system) {
            (AppThemeMode::System, Some(SystemAppearance::Light)) => AppThemeMode::Light,
            (AppThemeMode::System, Some(SystemAppearance::Dark)) => AppThemeMode::Dark,
            (mode, _) => mode,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppTextScale {
    #[default]
    Standard,
    Large,
    ExtraLarge,
}

impl AppTextScale {
    pub const ALL: [Self; 3] = [Self::Standard, Self::Large, Self::ExtraLarge];

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "Standard",
            Self::Large => "Large",
            Self::ExtraLarge => "Extra large",
        }
    }

    pub fn factor(self) -> f32 {
        match self {
            Self::Standard => 1.0,
            Self::Large => 1.15,
            Self::ExtraLarge => 1.3,
        }
    }
}

/// The color that marks selection, primary actions, focus, and links.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppAccent {
    /// The theme preset's own primary color.
    #[default]
    Default,
    Blue,
    Violet,
    Magenta,
    Red,
    Orange,
    Amber,
    Green,
    Teal,
    Cyan,
}

impl AppAccent {
    pub const ALL: [Self; 10] = [
        Self::Default,
        Self::Blue,
        Self::Violet,
        Self::Magenta,
        Self::Red,
        Self::Orange,
        Self::Amber,
        Self::Green,
        Self::Teal,
        Self::Cyan,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Blue => "Blue",
            Self::Violet => "Violet",
            Self::Magenta => "Magenta",
            Self::Red => "Red",
            Self::Orange => "Orange",
            Self::Amber => "Amber",
            Self::Green => "Green",
            Self::Teal => "Teal",
            Self::Cyan => "Cyan",
        }
    }

    /// The theme's decorative hue this accent takes its color from. Each preset tunes its
    /// hues for its own surfaces, so an accent suits Light, Dark, and Void alike.
    fn hue(self) -> Option<DecorativeHue> {
        Some(match self {
            Self::Default => return None,
            Self::Blue => DecorativeHue::Blue,
            Self::Violet => DecorativeHue::Violet,
            Self::Magenta => DecorativeHue::Magenta,
            Self::Red => DecorativeHue::Red,
            Self::Orange => DecorativeHue::Orange,
            Self::Amber => DecorativeHue::Amber,
            Self::Green => DecorativeHue::Green,
            Self::Teal => DecorativeHue::Teal,
            Self::Cyan => DecorativeHue::Cyan,
        })
    }
}

/// How much room controls and rows take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppDensity {
    #[default]
    Comfortable,
    /// Every control size steps down one notch, fitting more on screen.
    Compact,
}

impl AppDensity {
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    pub fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }

    /// The control size a surface draws at when it asks for `size`.
    fn applied(self, size: ControlSize) -> ControlSize {
        match (self, size) {
            (Self::Comfortable, size) => size,
            (Self::Compact, ControlSize::Large) => ControlSize::Medium,
            (Self::Compact, _) => ControlSize::Small,
        }
    }
}

/// The preferences applied on top of a theme preset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThemePreferences {
    pub text_scale: AppTextScale,
    pub accent: AppAccent,
    pub density: AppDensity,
}

impl From<AppTextScale> for ThemePreferences {
    fn from(text_scale: AppTextScale) -> Self {
        Self {
            text_scale,
            ..Self::default()
        }
    }
}

/// Resolve the concrete widget theme for a mode.
pub fn resolve_theme(mode: AppThemeMode) -> DefaultTheme {
    resolve_theme_with_preferences(mode, ThemePreferences::default())
}

pub fn resolve_theme_with_preferences(
    mode: AppThemeMode,
    preferences: impl Into<ThemePreferences>,
) -> DefaultTheme {
    resolve_sized_theme(mode, preferences, ControlSize::Medium)
}

/// Resolve the theme at a contextual control size, such as compact chrome.
pub fn resolve_sized_theme(
    mode: AppThemeMode,
    preferences: impl Into<ThemePreferences>,
    size: ControlSize,
) -> DefaultTheme {
    const MODES: usize = 4;
    const SCALES: usize = AppTextScale::ALL.len();
    const ACCENTS: usize = AppAccent::ALL.len();
    const SIZES: usize = 3;
    // Theme readers run throughout layout and paint, so resolve each finite
    // preference combination only once. Density only changes the size asked for.
    static THEMES: [std::sync::OnceLock<DefaultTheme>; MODES * SCALES * ACCENTS * SIZES] =
        [const { std::sync::OnceLock::new() }; MODES * SCALES * ACCENTS * SIZES];
    let preferences = preferences.into();
    let size = preferences.density.applied(size);
    let mode_index = match mode {
        AppThemeMode::Light => 0,
        AppThemeMode::Dark => 1,
        AppThemeMode::Void => 2,
        AppThemeMode::System => 3,
    };
    let scale_index = match preferences.text_scale {
        AppTextScale::Standard => 0,
        AppTextScale::Large => 1,
        AppTextScale::ExtraLarge => 2,
    };
    let accent_index = AppAccent::ALL
        .iter()
        .position(|accent| *accent == preferences.accent)
        .unwrap_or(0);
    let size_index = match size {
        ControlSize::Small => 0,
        ControlSize::Medium => 1,
        ControlSize::Large => 2,
    };
    let index = ((mode_index * SCALES + scale_index) * ACCENTS + accent_index) * SIZES + size_index;
    *THEMES[index].get_or_init(|| {
        let theme = build_theme(mode, preferences.text_scale, preferences.accent);
        if size == ControlSize::Medium {
            theme
        } else {
            theme.with_size(size)
        }
    })
}

fn build_theme(mode: AppThemeMode, text_scale: AppTextScale, accent: AppAccent) -> DefaultTheme {
    let mut theme = match mode {
        AppThemeMode::Light => DefaultTheme::light(),
        AppThemeMode::Void => DefaultTheme::void(),
        // An unresolved System choice has no OS preference to follow.
        AppThemeMode::Dark | AppThemeMode::System => DefaultTheme::dark(),
    };
    if let Some(hue) = accent.hue() {
        // The accent is the preset's own decorative hue, with the ink that hue already
        // carries on a solid fill. Every accent role is re-derived from it.
        let roles = theme.decorative.get(hue);
        theme.colors.primary = roles.solid;
        theme.colors.on_primary = roles.on_solid;
        theme.sync_derived_fields();
    }
    let factor = text_scale.factor();
    if factor == 1.0 {
        return theme;
    }
    // Scale SUI's own ramp. Control size stays a local layout choice, so the
    // preset's Medium metrics are re-derived from the scaled ramp unchanged.
    let text = &mut theme.text;
    for token in [
        &mut text.xs,
        &mut text.sm,
        &mut text.base,
        &mut text.lg,
        &mut text.xl,
        &mut text._2xl,
        &mut text._3xl,
        &mut text._4xl,
        &mut text._5xl,
        &mut text._6xl,
        &mut text._7xl,
        &mut text._8xl,
        &mut text._9xl,
    ] {
        token.size *= factor;
        token.line_height *= factor;
    }
    theme.with_size(ControlSize::Medium)
}

/// Decorative hues that identify agents, assigned in spawn order. Non-text use only: avatar
/// rings, presence dots, cluster edges, meter channels. Labels always use ink tokens.
const AGENT_HUE_ORDER: [DecorativeHue; 6] = [
    DecorativeHue::Cyan,
    DecorativeHue::Violet,
    DecorativeHue::Magenta,
    DecorativeHue::Amber,
    DecorativeHue::Green,
    DecorativeHue::Blue,
];

/// The six agent identity colors, taken from the theme's decorative palette.
pub fn agent_hues(theme: &DefaultTheme) -> [Color; 6] {
    AGENT_HUE_ORDER.map(|hue| theme.decorative.get(hue).solid)
}

/// A text style at one of the theme's type-ramp tokens.
pub fn token_text_style(
    theme: &DefaultTheme,
    token: ThemeTextToken,
    weight: FontWeight,
    color: Color,
) -> TextStyle {
    TextStyle {
        font_size: token.size,
        line_height: token.line_height,
        weight,
        color,
        ..theme.body_text_style()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui::ThemeShadow;

    #[test]
    fn void_mode_resolves_true_black_theme() {
        let theme = resolve_theme(AppThemeMode::Void);
        assert_eq!(theme.colors.name, "void");
        assert_eq!(theme.surfaces.window, Color::BLACK);
        // Void draws elevation with borders, never shadows.
        assert_eq!(theme.shadows.drop.sm, ThemeShadow::empty());
    }

    #[test]
    fn theme_mode_cycle_includes_void() {
        assert_eq!(AppThemeMode::Dark.next(), AppThemeMode::Void);
        assert_eq!(AppThemeMode::Void.next(), AppThemeMode::System);
        assert_eq!(AppThemeMode::Void.label(), "Void");
    }

    #[test]
    fn system_mode_follows_the_os_preference_when_one_is_reported() {
        let system = AppThemeMode::System;
        assert_eq!(
            system.resolved(Some(SystemAppearance::Light)),
            AppThemeMode::Light
        );
        assert_eq!(
            system.resolved(Some(SystemAppearance::Dark)),
            AppThemeMode::Dark
        );
        assert_eq!(system.resolved(None), AppThemeMode::System);
        // An explicit choice never follows the OS.
        assert_eq!(
            AppThemeMode::Void.resolved(Some(SystemAppearance::Light)),
            AppThemeMode::Void
        );
        assert_eq!(
            AppThemeMode::Light.resolved(Some(SystemAppearance::Dark)),
            AppThemeMode::Light
        );
    }

    #[test]
    fn void_round_trips_through_serde() {
        let json = serde_json::to_string(&AppThemeMode::Void).expect("serialize");
        assert_eq!(json, "\"void\"");
        let mode: AppThemeMode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(mode, AppThemeMode::Void);
    }

    #[test]
    fn an_accent_takes_the_presets_own_hue_and_rederives_every_accent_role() {
        for mode in [AppThemeMode::Light, AppThemeMode::Dark, AppThemeMode::Void] {
            let stock = resolve_theme(mode);
            let preferences = ThemePreferences {
                accent: AppAccent::Green,
                ..ThemePreferences::default()
            };
            let theme = resolve_theme_with_preferences(mode, preferences);
            let green = stock.decorative.get(DecorativeHue::Green);
            assert_eq!(theme.palette.accent, green.solid);
            assert_eq!(theme.palette.accent_text, green.on_solid);
            assert_ne!(theme.palette.accent, stock.palette.accent);
            assert_ne!(theme.palette.accent_hover, stock.palette.accent_hover);
            assert_ne!(theme.palette.focus_ring, stock.palette.focus_ring);
            // Only the accent changes: backgrounds and status colors are the preset's.
            assert_eq!(theme.surfaces.window, stock.surfaces.window);
            assert_eq!(theme.surfaces.sidebar, stock.surfaces.sidebar);
            assert_eq!(theme.palette.danger, stock.palette.danger);
            assert_eq!(theme.metrics, stock.metrics);
        }
    }

    #[test]
    fn compact_density_steps_every_control_size_down() {
        let compact = ThemePreferences {
            density: AppDensity::Compact,
            ..ThemePreferences::default()
        };
        let mode = AppThemeMode::Dark;
        let comfortable = ThemePreferences::default();
        assert_eq!(
            resolve_sized_theme(mode, compact, ControlSize::Medium),
            resolve_sized_theme(mode, comfortable, ControlSize::Small)
        );
        assert_eq!(
            resolve_sized_theme(mode, compact, ControlSize::Large),
            resolve_sized_theme(mode, comfortable, ControlSize::Medium)
        );
        // Chrome that is already small stays small.
        assert_eq!(
            resolve_sized_theme(mode, compact, ControlSize::Small),
            resolve_sized_theme(mode, comfortable, ControlSize::Small)
        );
        let theme = resolve_theme_with_preferences(mode, compact);
        assert!(theme.metrics.min_height < resolve_theme(mode).metrics.min_height);
        // Density leaves the reading text alone.
        assert_eq!(theme.text.base, resolve_theme(mode).text.base);
    }

    #[test]
    fn accent_and_density_round_trip_through_the_saved_preferences() {
        let json = serde_json::to_string(&(AppAccent::Magenta, AppDensity::Compact)).unwrap();
        assert_eq!(json, r#"["magenta","compact"]"#);
        let back: (AppAccent, AppDensity) = serde_json::from_str(&json).unwrap();
        assert_eq!(back, (AppAccent::Magenta, AppDensity::Compact));
    }

    #[test]
    fn standard_text_uses_the_stock_presets_unchanged() {
        assert_eq!(resolve_theme(AppThemeMode::Light), DefaultTheme::light());
        assert_eq!(resolve_theme(AppThemeMode::Dark), DefaultTheme::dark());
        assert_eq!(resolve_theme(AppThemeMode::System), DefaultTheme::dark());
        assert_eq!(resolve_theme(AppThemeMode::Void), DefaultTheme::void());
    }

    #[test]
    fn text_scale_multiplies_the_stock_ramp_only() {
        let standard = resolve_theme_with_preferences(AppThemeMode::Dark, AppTextScale::Standard);
        let large = resolve_theme_with_preferences(AppThemeMode::Dark, AppTextScale::Large);

        assert_eq!(standard.text.base, DefaultTheme::dark().text.base);
        assert!(large.text.base.size > standard.text.base.size);
        assert!(large.typography.body_font_size > standard.typography.body_font_size);
        assert_eq!(large.metrics.min_height, standard.metrics.min_height);
        assert_eq!(large.surfaces, standard.surfaces);
    }

    #[test]
    fn agent_hues_come_from_the_decorative_palette() {
        let theme = resolve_theme(AppThemeMode::Dark);
        let hues = agent_hues(&theme);
        assert_eq!(hues[0], theme.decorative.get(DecorativeHue::Cyan).solid);
        for (index, hue) in hues.iter().enumerate() {
            assert!(!hues[index + 1..].contains(hue), "agent hues are distinct");
        }
    }
}
