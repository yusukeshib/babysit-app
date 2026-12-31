//! The app's design system: macOS roles mapped to fonts, colors and sizes.
//!
//! Definitions name roles ([`TextStyle`], [`Surface`], button variants);
//! everything concrete lives here. Colors follow the system appearance
//! (light or dark) and the user's accent color.

use babysit_app_core::ui::data::{DEFAULT_TEXT_SCALE, is_text_scale};
use babysit_app_core::ui::script::{self, Theme as PluginTheme};
use babysit_app_core::ui::{Surface, TextStyle, Tint};
use gpui_kit::component::Theme;
use gpui_kit::*;

/// The system UI font (SF Pro).
const SYSTEM_UI_FONT: &str = ".SystemUIFont";

/// The family of text: the one chosen in Settings ([`set_fonts`]), else
/// the system's (SF Pro).
pub fn ui_font() -> SharedString {
    chosen_fonts()
        .ui
        .unwrap_or_else(|| SharedString::new_static(SYSTEM_UI_FONT))
}

/// The family of monospaced text: the one chosen in Settings, else the
/// system's ([`system_mono_font`]).
pub fn mono_font() -> SharedString {
    chosen_fonts()
        .mono
        .unwrap_or_else(|| SharedString::new_static(system_mono_font()))
}

/// The system's monospaced family: SF Mono, registered by [`load_fonts`]
/// (macOS does not list it as a family).
#[cfg(not(target_os = "ios"))]
fn system_mono_font() -> &'static str {
    MONO_FAMILY.get().copied().unwrap_or(SYSTEM_MONO_FAMILY)
}
/// Monospaced text on iOS: Noto Sans Mono, embedded (see [`load_fonts`]).
#[cfg(target_os = "ios")]
fn system_mono_font() -> &'static str {
    "Noto Sans Mono"
}

/// The families chosen in Settings and in use (`None`: the system's).
/// The app has one set of fonts, as it has one text size.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fonts {
    pub ui: Option<SharedString>,
    pub mono: Option<SharedString>,
}

static CHOSEN_FONTS: std::sync::RwLock<Fonts> = std::sync::RwLock::new(Fonts {
    ui: None,
    mono: None,
});

/// The families in use ([`set_fonts`]).
pub fn chosen_fonts() -> Fonts {
    CHOSEN_FONTS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// The font families that can be chosen, sorted: the installed ones
/// and the embedded ones ([`load_fonts`]), without the system's hidden
/// ones (`.SF NS`, ...).
#[cfg(not(target_os = "ios"))]
pub fn font_families(cx: &App) -> Vec<String> {
    cx.text_system()
        .all_font_names()
        .into_iter()
        .filter(|f| !f.is_empty() && !f.starts_with('.'))
        .collect()
}
/// The font families that can be chosen on iOS, sorted: the embedded
/// ones ([`load_fonts`]). GPUI's iOS text system loads no installed font
/// but the system UI font, so they are the only ones there are.
#[cfg(target_os = "ios")]
pub fn font_families(_: &App) -> Vec<String> {
    let mut families: Vec<String> = EMBEDDED_FONTS
        .iter()
        .map(|(family, _)| (*family).to_owned())
        .collect();
    families.sort_unstable();
    families.dedup();
    families
}

/// Uses the families `ui` and `mono` (`None`: the system's) for every
/// text from the next frame on, GPUI Kit's controls included. A family
/// that is not in `families` (one that is no longer installed) is the
/// system's. Returns the fonts in use.
pub fn set_fonts(ui: Option<&str>, mono: Option<&str>, families: &[String], cx: &mut App) -> Fonts {
    let fonts = Fonts {
        ui: installed(ui, families),
        mono: installed(mono, families),
    };
    *CHOSEN_FONTS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = fonts.clone();
    apply_theme_fonts(cx);
    fonts
}

/// `family` when it is one of `families`.
fn installed(family: Option<&str>, families: &[String]) -> Option<SharedString> {
    let family = family?;
    families
        .iter()
        .any(|known| known == family)
        .then(|| SharedString::from(family.to_owned()))
}

/// GPUI Kit's theme takes the fonts in use (text fields, selects, menus).
fn apply_theme_fonts(cx: &mut App) {
    if cx.try_global::<Theme>().is_none() {
        return;
    }
    Theme::update(cx, |t| {
        t.font_family = ui_font();
        t.mono_font_family = mono_font();
    });
}

/// The family [`load_fonts`] registered.
#[cfg(not(target_os = "ios"))]
static MONO_FAMILY: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// The system's SF Mono (`/System/Library/Fonts/SFNSMono.ttf`). It is a
/// variable font, and GPUI loads only its default (regular) instance from
/// it, so every weight renders regular.
#[cfg(not(target_os = "ios"))]
const SYSTEM_MONO_FAMILY: &str = ".SF NS Mono";

/// The static SF Mono faces Terminal ships, one file per weight, so a
/// semibold role (`code_strong`) gets a real semibold.
#[cfg(not(target_os = "ios"))]
const TERMINAL_MONO_FAMILY: &str = "SF Mono";

/// The fonts the app embeds, with their families. All are under the SIL
/// Open Font License (`fonts/lato`, `ios/fonts`).
///
/// - Lato, on both platforms, so it can be chosen in Settings without
///   installing it (the Mac) and at all (iOS). Its regular and bold
///   faces, upright and italic: GPUI picks bold for semibold and regular
///   for medium.
/// - On iOS, Noto Sans Mono, the monospaced font there, and Noto Sans: a
///   family of GPUI's fallback stack, which a family that cannot be found
///   resolves to instead of panicking (GPUI Kit's theme probes one at its
///   init).
const EMBEDDED_FONTS: &[(&str, &[u8])] = &[
    (
        "Lato",
        include_bytes!("../../../fonts/lato/Lato-Regular.ttf"),
    ),
    (
        "Lato",
        include_bytes!("../../../fonts/lato/Lato-Italic.ttf"),
    ),
    ("Lato", include_bytes!("../../../fonts/lato/Lato-Bold.ttf")),
    (
        "Lato",
        include_bytes!("../../../fonts/lato/Lato-BoldItalic.ttf"),
    ),
    #[cfg(target_os = "ios")]
    (
        "Noto Sans",
        include_bytes!("../../../ios/fonts/NotoSans-Regular.ttf"),
    ),
    #[cfg(target_os = "ios")]
    (
        "Noto Sans Mono",
        include_bytes!("../../../ios/fonts/NotoSansMono-Regular.ttf"),
    ),
    #[cfg(target_os = "ios")]
    (
        "Noto Sans Mono",
        include_bytes!("../../../ios/fonts/NotoSansMono-Bold.ttf"),
    ),
];

/// Registers the embedded fonts ([`EMBEDDED_FONTS`]) and, on the Mac, SF
/// Mono with the text system (once per process).
pub fn load_fonts(cx: &App) {
    static LOADED: std::sync::Once = std::sync::Once::new();
    LOADED.call_once(|| {
        let fonts = EMBEDDED_FONTS
            .iter()
            .map(|(_, bytes)| std::borrow::Cow::Borrowed(*bytes))
            .collect();
        if let Err(e) = cx.text_system().add_fonts(fonts) {
            eprintln!("babysit-app: cannot load the embedded fonts: {e:#}");
        }
        #[cfg(not(target_os = "ios"))]
        load_sf_mono(cx);
    });
}

/// Registers SF Mono: Terminal's static faces when they are there, else
/// the system's variable font.
#[cfg(not(target_os = "ios"))]
fn load_sf_mono(cx: &App) {
    const TERMINAL_FONTS: &str =
        "/System/Applications/Utilities/Terminal.app/Contents/Resources/Fonts";
    MONO_FAMILY.get_or_init(|| {
        // All four faces or none: a family without its semibold would
        // render `code_strong` regular again.
        let terminal: Option<Vec<std::borrow::Cow<'static, [u8]>>> =
            ["Regular", "RegularItalic", "Semibold", "SemiboldItalic"]
                .iter()
                .map(|w| {
                    std::fs::read(format!("{TERMINAL_FONTS}/SF-Mono-{w}.otf"))
                        .ok()
                        .map(std::borrow::Cow::Owned)
                })
                .collect();
        if let Some(fonts) = terminal {
            match cx.text_system().add_fonts(fonts) {
                Ok(()) => return TERMINAL_MONO_FAMILY,
                Err(e) => eprintln!("babysit-app: cannot load Terminal's SF Mono: {e:#}"),
            }
        }
        let fonts: Vec<std::borrow::Cow<'static, [u8]>> = [
            "/System/Library/Fonts/SFNSMono.ttf",
            "/System/Library/Fonts/SFNSMonoItalic.ttf",
        ]
        .iter()
        .filter_map(|p| std::fs::read(p).ok())
        .map(std::borrow::Cow::Owned)
        .collect();
        if let Err(e) = cx.text_system().add_fonts(fonts) {
            eprintln!("babysit-app: cannot load SF Mono: {e:#}");
        }
        SYSTEM_MONO_FAMILY
    });
}

/// Height of a source-list row at the default text size.
pub const ROW_HEIGHT: f32 = 28.;

/// The type scale: the steps every text size is one of, in the Mac's
/// points (at the default text size). A text role is a step
/// ([`text_metrics`]); [`type_size`] turns a step into this platform's
/// size. Nothing else picks a text size of its own.
pub mod type_scale {
    /// A large title.
    pub const LARGE_TITLE: f32 = 26.;
    /// Body text: the transcript, controls, list rows.
    pub const BODY: f32 = 13.;
    /// Monospaced code.
    pub const CODE: f32 = 12.;
    /// Secondary lines: subtitles, the status line, captions.
    pub const CAPTION: f32 = 11.;
}

/// A step of the [`type_scale`] at this platform's size: the points
/// themselves on the Mac (the caller scales them by [`TextSize`]); on iOS
/// the Dynamic Type style of the step ([`dynamic_type::sizes`], scaled by
/// [`TextScale`]): Large Title, Body (17 pt at the default setting),
/// Subheadline (15) and Footnote (13), Slack's iOS steps (messages and
/// sidebar 17, code blocks 15, timestamps and secondary lines 13). A
/// value that is not a step is set in proportion to Body.
pub fn type_size(points: f32) -> f32 {
    #[cfg(target_os = "ios")]
    {
        let t = dynamic_type::sizes();
        if points == type_scale::LARGE_TITLE {
            t.large_title
        } else if points == type_scale::BODY {
            t.body
        } else if points == type_scale::CODE {
            t.subheadline
        } else if points == type_scale::CAPTION {
            t.footnote
        } else {
            t.body * points / type_scale::BODY
        }
    }
    #[cfg(not(target_os = "ios"))]
    {
        points
    }
}

/// The body text size by default, in points.
pub const DEFAULT_TEXT_SIZE: f32 = type_scale::BODY;
/// The window's text size: the body size every role is scaled from. Text
/// fields and menus (GPUI Kit's rem-sized controls) follow through the
/// theme's font size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextSize(pub f32);

impl Global for TextSize {}

impl Default for TextSize {
    fn default() -> Self {
        Self(DEFAULT_TEXT_SIZE)
    }
}

impl TextSize {
    /// The window's text size (the default before one is set).
    pub fn global(cx: &App) -> Self {
        cx.try_global::<TextSize>().copied().unwrap_or_default()
    }

    /// How much larger than the default every text role is.
    pub fn scale(self) -> f32 {
        self.0 / DEFAULT_TEXT_SIZE
    }
}

/// Sets the window's text size: the roles' sizes and GPUI Kit's theme (text
/// fields, menus).
pub fn set_text_size(size: TextSize, cx: &mut App) {
    cx.set_global(size);
    apply_theme_text_size(size, cx);
}

/// The iOS app's Text Size setting: a percentage of the system's Dynamic
/// Type sizes (one of `data::TEXT_SCALES`; 100 matches the system). Every
/// text role follows it; touch target sizes ([`touch`]) do not. The Mac
/// keeps it but does not use it: its text size is [`TextSize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextScale(pub u16);

impl Global for TextScale {}

impl Default for TextScale {
    fn default() -> Self {
        Self(DEFAULT_TEXT_SCALE)
    }
}

#[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
impl TextScale {
    /// The app's text scale (the default before one is set).
    pub fn global(cx: &App) -> Self {
        cx.try_global::<TextScale>().copied().unwrap_or_default()
    }

    /// `scale` when it is one of the steps, else the default.
    pub fn valid(scale: Option<u16>) -> Self {
        Self(
            scale
                .filter(|s| is_text_scale(*s))
                .unwrap_or(DEFAULT_TEXT_SCALE),
        )
    }

    /// The factor the system's sizes are multiplied by.
    pub fn factor(self) -> f32 {
        f32::from(self.0) / 100.
    }
}

/// Sets the app's text scale: on iOS the Dynamic Type sizes every role
/// reads ([`dynamic_type::sizes`]) and GPUI Kit's theme follow it.
pub fn set_text_scale(scale: TextScale, cx: &mut App) {
    cx.set_global(scale);
    #[cfg(target_os = "ios")]
    dynamic_type::set_scale(scale.factor());
    apply_theme_text_size(TextSize::global(cx), cx);
}

/// GPUI Kit's controls (selects, their lists, fields) take the theme's
/// sizes: the Body and Code steps of the [`type_scale`], the
/// transcript's, at the window's text size on the Mac.
fn apply_theme_text_size(size: TextSize, cx: &mut App) {
    let k = mac_scale(size.scale());
    let text = type_size(type_scale::BODY) * k;
    let mono = type_size(type_scale::CODE) * k;
    Theme::update(cx, |t| {
        t.font_size = px(text);
        t.mono_font_size = px(mono);
    });
}
/// Height of the title bar area (traffic lights, pane titles).
pub const TITLEBAR_HEIGHT: f32 = 52.;
/// Corner radius of rows, buttons and fields.
pub const RADIUS: f32 = 6.;

/// Semantic colors for the current appearance.
#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub label: Hsla,
    pub secondary: Hsla,
    pub tertiary: Hsla,
    pub quaternary: Hsla,
    pub separator: Hsla,
    pub accent: Hsla,
    /// Text on the accent color.
    pub on_accent: Hsla,
    pub red: Hsla,
    pub orange: Hsla,
    pub green: Hsla,
    pub blue: Hsla,
    pub purple: Hsla,
    /// Menu material (opaque enough to read without the system blur), its
    /// hairline border and separators.
    pub menu: Hsla,
    pub menu_border: Hsla,
    pub menu_separator: Hsla,
    pub window: Hsla,
    pub content: Hsla,
    pub sidebar: Hsla,
    pub band: Hsla,
    pub card: Hsla,
    /// An iPhone sheet's background and its grouped rows (iOS's grouped
    /// background and its secondary, elevated in dark mode).
    pub sheet: Hsla,
    pub sheet_row: Hsla,
    pub code: Hsla,
    /// Pointer over a row or borderless button.
    pub hover: Hsla,
    /// Selected row while the window is inactive.
    pub inactive_selection: Hsla,
    /// Push-button bezel.
    pub control: Hsla,
    pub control_border: Hsla,
    pub backdrop: Hsla,
    /// Toast material (a floating notice: translucent, dark in dark mode
    /// and light in light mode) and its hairline border.
    pub toast: Hsla,
    pub toast_border: Hsla,
    /// Code by role, where a plugin chose a color.
    syntax: [Option<Hsla>; 7],
}

impl Global for Palette {}

fn gray(l: f32, a: f32) -> Hsla {
    hsla(0., 0., l, a)
}

fn rgb_hsla(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// The role of code whose color `ui.theme` calls `name`.
fn syntax_role(name: &str) -> Option<crate::syntax::Role> {
    use crate::syntax::Role;
    Some(match name {
        "syntax_keyword" => Role::Keyword,
        "syntax_string" => Role::String,
        "syntax_comment" => Role::Comment,
        "syntax_number" => Role::Number,
        "syntax_type" => Role::Type,
        "syntax_function" => Role::Function,
        "syntax_link" => Role::Link,
        _ => return None,
    })
}

/// `0xrrggbbaa`.
fn rgba_hsla(c: u32) -> Hsla {
    let mut out = rgb_hsla(c >> 8);
    out.a = (c & 0xff) as f32 / 255.;
    out
}

impl Palette {
    /// With the colors plugins chose for this look.
    fn themed(mut self, theme: &PluginTheme, dark: bool) -> Self {
        let chosen = if dark { &theme.dark } else { &theme.light };
        for (name, c) in chosen {
            if let Some(color) = self.named(name) {
                *color = rgba_hsla(*c);
            } else if let Some(role) = syntax_role(name) {
                self.syntax[role as usize] = Some(rgba_hsla(*c));
            }
        }
        self
    }

    /// The color `ui.theme` calls `name`.
    fn named(&mut self, name: &str) -> Option<&mut Hsla> {
        Some(match name {
            "label" => &mut self.label,
            "secondary" => &mut self.secondary,
            "tertiary" => &mut self.tertiary,
            "quaternary" => &mut self.quaternary,
            "separator" => &mut self.separator,
            "accent" => &mut self.accent,
            "on_accent" => &mut self.on_accent,
            "red" => &mut self.red,
            "orange" => &mut self.orange,
            "green" => &mut self.green,
            "blue" => &mut self.blue,
            "purple" => &mut self.purple,
            "menu" => &mut self.menu,
            "menu_border" => &mut self.menu_border,
            "menu_separator" => &mut self.menu_separator,
            "window" => &mut self.window,
            "content" => &mut self.content,
            "sidebar" => &mut self.sidebar,
            "band" => &mut self.band,
            "card" => &mut self.card,
            "sheet" => &mut self.sheet,
            "sheet_row" => &mut self.sheet_row,
            "code" => &mut self.code,
            "hover" => &mut self.hover,
            "inactive_selection" => &mut self.inactive_selection,
            "control" => &mut self.control,
            "control_border" => &mut self.control_border,
            "backdrop" => &mut self.backdrop,
            "toast" => &mut self.toast,
            "toast_border" => &mut self.toast_border,
            _ => return None,
        })
    }

    /// The color of code of `role`: Xcode's default theme for the
    /// appearance (Default (Light) / Default (Dark)).
    pub fn syntax(&self, role: crate::syntax::Role) -> Hsla {
        use crate::syntax::Role;
        if let Some(c) = self.syntax[role as usize] {
            return c;
        }
        // Light text on a dark appearance.
        let dark = self.label.l > 0.5;
        rgb_hsla(match (role, dark) {
            (Role::Keyword, false) => 0x9B2393,
            (Role::Keyword, true) => 0xFC5FA3,
            (Role::String, false) => 0xC41A16,
            (Role::String, true) => 0xFC6A5D,
            (Role::Comment, false) => 0x5D6C79,
            (Role::Comment, true) => 0x6C7986,
            (Role::Number, false) => 0x1C00CF,
            (Role::Number, true) => 0xD0BF69,
            (Role::Type, false) => 0x0B4F79,
            (Role::Type, true) => 0x5DD8FF,
            (Role::Function, false) => 0x326D74,
            (Role::Function, true) => 0x67B7A4,
            (Role::Link, false) => 0x0E0EFF,
            (Role::Link, true) => 0x5482FF,
        })
    }

    pub fn new(dark: bool, accent: Accent) -> Self {
        let p = Self::mac(dark, accent);
        #[cfg(target_os = "ios")]
        let p = p.ios(dark);
        p
    }

    /// iOS: the values of UIKit's semantic colors (`systemBackground`,
    /// `label`, `secondaryLabel`, `separator`, `systemFill`, ...) and its
    /// system colors, in light and dark.
    #[cfg(target_os = "ios")]
    fn ios(self, dark: bool) -> Self {
        let rgba = |c: u32, a: f32| {
            let mut h = rgb_hsla(c);
            h.a = a;
            h
        };
        if dark {
            Self {
                label: gray(1., 1.),
                secondary: rgba(0xEBEBF5, 0.6),
                tertiary: rgba(0xEBEBF5, 0.3),
                quaternary: rgba(0xEBEBF5, 0.16),
                separator: rgba(0x545458, 0.65),
                accent: rgb_hsla(0x0A84FF),
                // The elevated backgrounds (`systemBackground` as a
                // presented page has it, then its secondary and tertiary
                // levels): a dark gray as the Mac's content, not black.
                menu: rgb_hsla(0x2C2C2E),
                menu_border: gray(1., 0.08),
                menu_separator: rgba(0x545458, 0.65),
                window: rgb_hsla(0x1C1C1E),
                content: rgb_hsla(0x1C1C1E),
                sidebar: rgb_hsla(0x1C1C1E),
                band: rgba(0x767680, 0.24),
                card: rgb_hsla(0x2C2C2E),
                sheet: rgb_hsla(0x1C1C1E),
                sheet_row: rgb_hsla(0x2C2C2E),
                code: rgba(0x767680, 0.24),
                hover: rgba(0x787880, 0.36),
                control: rgba(0x767680, 0.24),
                control_border: rgba(0x545458, 0.65),
                backdrop: gray(0., 0.48),
                ..self
            }
        } else {
            Self {
                label: gray(0., 1.),
                secondary: rgba(0x3C3C43, 0.6),
                tertiary: rgba(0x3C3C43, 0.3),
                quaternary: rgba(0x3C3C43, 0.18),
                separator: rgba(0x3C3C43, 0.29),
                accent: rgb_hsla(0x007AFF),
                menu: rgb_hsla(0xF9F9F9),
                menu_border: gray(0., 0.08),
                menu_separator: rgba(0x3C3C43, 0.29),
                window: rgb_hsla(0xFFFFFF),
                content: rgb_hsla(0xFFFFFF),
                sidebar: rgb_hsla(0xFFFFFF),
                band: rgba(0x767680, 0.12),
                card: rgb_hsla(0xF2F2F7),
                sheet: rgb_hsla(0xF2F2F7),
                sheet_row: rgb_hsla(0xFFFFFF),
                code: rgba(0x767680, 0.12),
                hover: rgba(0x787880, 0.2),
                control: rgba(0x767680, 0.12),
                control_border: rgba(0x3C3C43, 0.29),
                backdrop: gray(0., 0.2),
                ..self
            }
        }
    }

    fn mac(dark: bool, accent: Accent) -> Self {
        let accent = accent.color(dark);
        if dark {
            Self {
                label: gray(1., 0.85),
                secondary: gray(1., 0.55),
                tertiary: gray(1., 0.25),
                quaternary: gray(1., 0.1),
                separator: gray(1., 0.1),
                accent,
                on_accent: gray(1., 1.),
                red: rgb_hsla(0xFF453A),
                orange: rgb_hsla(0xFF9F0A),
                green: rgb_hsla(0x32D74B),
                blue: rgb_hsla(0x0A84FF),
                purple: rgb_hsla(0xBF5AF2),
                menu: hsla(0., 0., 0.165, 0.97),
                menu_border: gray(1., 0.14),
                menu_separator: gray(1., 0.12),
                window: gray(0.16, 1.),
                content: gray(0.118, 1.),
                sidebar: gray(0.17, 0.72),
                band: gray(1., 0.05),
                card: gray(1., 0.04),
                sheet: gray(0.16, 1.),
                sheet_row: gray(0.22, 1.),
                code: gray(1., 0.05),
                hover: gray(1., 0.06),
                inactive_selection: gray(1., 0.1),
                control: gray(1., 0.14),
                control_border: gray(0., 0.),
                backdrop: gray(0., 0.25),
                toast: gray(0.2, 0.92),
                toast_border: gray(1., 0.12),
                syntax: [None; 7],
            }
        } else {
            Self {
                label: gray(0., 0.85),
                secondary: gray(0., 0.5),
                tertiary: gray(0., 0.26),
                quaternary: gray(0., 0.1),
                separator: gray(0., 0.1),
                accent,
                on_accent: gray(1., 1.),
                red: rgb_hsla(0xFF3B30),
                orange: rgb_hsla(0xFF9500),
                green: rgb_hsla(0x28CD41),
                blue: rgb_hsla(0x007AFF),
                purple: rgb_hsla(0xAF52DE),
                menu: hsla(0., 0., 0.965, 0.97),
                menu_border: gray(0., 0.14),
                menu_separator: gray(0., 0.1),
                window: gray(0.925, 1.),
                content: gray(1., 1.),
                sidebar: gray(0.93, 0.72),
                band: gray(0., 0.035),
                card: gray(0., 0.025),
                sheet: gray(0.925, 1.),
                sheet_row: gray(1., 1.),
                code: gray(0., 0.035),
                hover: gray(0., 0.05),
                inactive_selection: gray(0., 0.1),
                control: gray(1., 1.),
                control_border: gray(0., 0.14),
                backdrop: gray(0., 0.12),
                toast: gray(0.99, 0.92),
                toast_border: gray(0., 0.12),
                syntax: [None; 7],
            }
        }
    }

    pub fn global(cx: &App) -> &Palette {
        cx.global::<Palette>()
    }

    pub fn surface(&self, s: Surface) -> Hsla {
        match s {
            Surface::Sidebar | Surface::Bar => self.sidebar,
            Surface::Content => self.content,
            Surface::Band => self.band,
            Surface::Card | Surface::Attention => self.card,
            Surface::AccentBand => self.accent.opacity(0.12),
            Surface::Code => self.code,
        }
    }

    pub fn tint(&self, t: Tint) -> Hsla {
        match t {
            Tint::Accent => self.accent,
            Tint::Red => self.red,
            Tint::Orange => self.orange,
            Tint::Green => self.green,
            Tint::Blue => self.blue,
            Tint::Purple => self.purple,
            Tint::Color(c) => rgba_hsla(c),
        }
    }

    pub fn text_color(&self, s: TextStyle) -> Hsla {
        match s {
            TextStyle::LargeTitle
            | TextStyle::Title
            | TextStyle::Body
            | TextStyle::Code
            | TextStyle::CodeStrong
            | TextStyle::Diff => self.label,
            TextStyle::Headline
            | TextStyle::Secondary
            | TextStyle::Caption
            | TextStyle::Numeric
            | TextStyle::CodeSecondary => self.secondary,
            TextStyle::Tertiary | TextStyle::CodeTertiary => self.tertiary,
            TextStyle::Error | TextStyle::CodeError => self.red,
        }
    }
}

/// Font metrics of a text role: size ([`type_size`] of its step, in the
/// Mac's points before the window's text size), weight, monospaced.
pub fn text_metrics(s: TextStyle) -> (f32, FontWeight, bool) {
    let (step, weight, mono) = text_step(s);
    (type_size(step), weight, mono)
}

/// A text role's step of the [`type_scale`], weight and whether it is
/// monospaced: one table for every platform.
fn text_step(s: TextStyle) -> (f32, FontWeight, bool) {
    use type_scale::{BODY, CAPTION, CODE, LARGE_TITLE};
    match s {
        TextStyle::LargeTitle => (LARGE_TITLE, FontWeight::BOLD, false),
        TextStyle::Title => (BODY, FontWeight::SEMIBOLD, false),
        TextStyle::Headline => (CAPTION, FontWeight::SEMIBOLD, false),
        TextStyle::Body | TextStyle::Secondary | TextStyle::Error => {
            (BODY, FontWeight::NORMAL, false)
        }
        TextStyle::Caption | TextStyle::Tertiary | TextStyle::Numeric => {
            (CAPTION, FontWeight::NORMAL, false)
        }
        TextStyle::Code
        | TextStyle::CodeSecondary
        | TextStyle::CodeTertiary
        | TextStyle::CodeError
        | TextStyle::Diff => (CODE, FontWeight::NORMAL, true),
        // The embedded Noto Sans Mono (iOS) has Regular and Bold only.
        TextStyle::CodeStrong => (
            CODE,
            if cfg!(target_os = "ios") {
                FontWeight::BOLD
            } else {
                FontWeight::SEMIBOLD
            },
            true,
        ),
    }
}

/// Text sizes on iOS: the system's Dynamic Type sizes for the user's
/// text size setting (Settings > Display & Brightness > Text Size), read
/// with `UIFont.preferredFont(forTextStyle:)`, times the app's own Text
/// Size setting ([`super::TextScale`], [`set_scale`]).
#[cfg(target_os = "ios")]
pub mod dynamic_type {
    use std::cell::Cell;

    use objc2_ui_kit::{
        UIFont, UIFontTextStyle, UIFontTextStyleBody, UIFontTextStyleFootnote,
        UIFontTextStyleLargeTitle, UIFontTextStyleSubheadline,
    };

    /// The point sizes of the text styles the app uses: the steps of the
    /// type scale ([`super::type_size`]).
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Sizes {
        /// Large Title (34 pt at the default setting).
        pub large_title: f32,
        /// Body (17 pt).
        pub body: f32,
        /// Subheadline (15 pt).
        pub subheadline: f32,
        /// Footnote (13 pt).
        pub footnote: f32,
    }

    thread_local! {
        /// The system's sizes, unscaled.
        static SIZES: Cell<Option<Sizes>> = const { Cell::new(None) };
        /// The app's text scale (1 matches the system).
        static SCALE: Cell<f32> = const { Cell::new(1.) };
    }

    /// Multiplies every size by `factor` from now on (the app's Text Size
    /// setting).
    pub fn set_scale(factor: f32) {
        SCALE.set(factor);
    }

    /// The sizes for the current setting (the system's read once, until
    /// [`refresh`]), scaled.
    pub fn sizes() -> Sizes {
        let s = system_sizes();
        let k = SCALE.get();
        Sizes {
            large_title: s.large_title * k,
            body: s.body * k,
            subheadline: s.subheadline * k,
            footnote: s.footnote * k,
        }
    }

    fn system_sizes() -> Sizes {
        if let Some(s) = SIZES.get() {
            return s;
        }
        let size = |style: &UIFontTextStyle| {
            // SAFETY: a font UIKit returned; reading its size has no side
            // effects.
            unsafe { UIFont::preferredFontForTextStyle(style).pointSize() as f32 }
        };
        // SAFETY: UIKit's text style constants, read on the main thread.
        let s = unsafe {
            Sizes {
                large_title: size(UIFontTextStyleLargeTitle),
                body: size(UIFontTextStyleBody),
                subheadline: size(UIFontTextStyleSubheadline),
                footnote: size(UIFontTextStyleFootnote),
            }
        };
        SIZES.set(Some(s));
        s
    }

    /// Reads the sizes again at the next use: the setting may have changed
    /// while the app was in the background. Returns whether they changed.
    pub fn refresh() -> bool {
        let old = SIZES.take();
        old != Some(system_sizes())
    }
}

/// Sizes of controls on a touch screen, from Apple's Human Interface
/// Guidelines (they do not follow the text size).
pub mod touch {
    /// Smallest side of anything that can be tapped.
    pub const TARGET: f32 = 44.;
    /// An icon in a button or a row.
    pub const ICON: f32 = 20.;
    /// A symbol in a bar (Back, `+`, `⋯`).
    pub const BAR_ICON: f32 = 22.;
    /// Height of a button with a label.
    pub const BUTTON_HEIGHT: f32 = 36.;
    /// Height of a list row.
    pub const ROW_HEIGHT: f32 = 44.;
}

/// `scale` (the window's text size, ⌘+ / ⌘-) on the Mac; 1 on iOS, whose
/// sizes follow Dynamic Type and [`TextScale`] instead.
fn mac_scale(scale: f32) -> f32 {
    if cfg!(target_os = "ios") { 1. } else { scale }
}

/// The size of controls' text (buttons, list rows, fields): the Body step
/// ([`type_size`]), scaled by `scale` on the Mac.
pub fn control_text_size(scale: f32) -> f32 {
    type_size(type_scale::BODY) * mac_scale(scale)
}

/// The window's base text size: the Body step ([`type_size`]), scaled by
/// `scale` on the Mac.
pub fn base_text_size(scale: f32) -> f32 {
    type_size(type_scale::BODY) * mac_scale(scale)
}

/// The user's accent color (System Settings > Appearance).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accent {
    Blue,
    Purple,
    Pink,
    Red,
    Orange,
    Yellow,
    Green,
    Graphite,
}

impl Accent {
    /// Reads `AppleAccentColor` (absent: blue, the multicolor default).
    pub fn from_system() -> Self {
        // iOS has no such setting (and nothing may start a process there).
        if cfg!(target_os = "ios") {
            return Accent::Blue;
        }
        let out = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleAccentColor"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let value = out
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .and_then(|s| s.trim().parse::<i32>().ok());
        match value {
            Some(-1) => Accent::Graphite,
            Some(0) => Accent::Red,
            Some(1) => Accent::Orange,
            Some(2) => Accent::Yellow,
            Some(3) => Accent::Green,
            Some(5) => Accent::Purple,
            Some(6) => Accent::Pink,
            _ => Accent::Blue,
        }
    }

    fn color(self, dark: bool) -> Hsla {
        let hex = match (self, dark) {
            (Accent::Blue, false) => 0x007AFF,
            (Accent::Blue, true) => 0x0A84FF,
            (Accent::Purple, false) => 0xAF52DE,
            (Accent::Purple, true) => 0xBF5AF2,
            (Accent::Pink, false) => 0xFF2D55,
            (Accent::Pink, true) => 0xFF375F,
            (Accent::Red, false) => 0xFF3B30,
            (Accent::Red, true) => 0xFF453A,
            (Accent::Orange, false) => 0xFF9500,
            (Accent::Orange, true) => 0xFF9F0A,
            (Accent::Yellow, false) => 0xFFCC00,
            (Accent::Yellow, true) => 0xFFD60A,
            (Accent::Green, false) => 0x28CD41,
            (Accent::Green, true) => 0x32D74B,
            (Accent::Graphite, _) => 0x8C8C8C,
        };
        rgb_hsla(hex)
    }
}

/// Applies the appearance of `window` (light or dark) to the palette and to
/// GPUI Kit's theme (used by text fields and menus).
pub fn apply_appearance(accent: Accent, window: &mut Window, cx: &mut App) {
    let dark = matches!(
        window.appearance(),
        WindowAppearance::Dark | WindowAppearance::VibrantDark
    );
    let p = Palette::new(dark, accent).themed(&script::current().theme(), dark);
    cx.set_global(p);
    // The status bar's time and icons stay readable on the window.
    #[cfg(target_os = "ios")]
    gpui_platform_ios::ios::set_status_bar_style(if dark {
        gpui_platform_ios::StatusBarContentStyle::Light
    } else {
        gpui_platform_ios::StatusBarContentStyle::Dark
    });
    Theme::sync_system_appearance(Some(window), cx);
    // Overlay scroll bars as System Settings says (shown while scrolling).
    Theme::sync_scrollbar_appearance(cx);
    Theme::update(cx, |t| {
        t.font_family = ui_font();
        t.mono_font_family = mono_font();
        t.radius = px(RADIUS);
        t.primary = p.accent;
        t.primary_hover = p.accent.opacity(0.9);
        t.primary_active = p.accent.opacity(0.8);
        t.primary_foreground = p.on_accent;
        t.ring = p.accent.opacity(0.5);
        t.selection = p.accent.opacity(0.3);
        t.foreground = p.label;
        t.muted_foreground = p.secondary;
        t.border = p.separator;
        t.input = p.control_border;
        t.background = p.content;
        t.link = p.accent;
        // GPUI Kit's pop-ups (a select's list, tooltips) are menus: the
        // menu material, as the app's own menus.
        t.popover = p.menu;
        t.popover_foreground = p.label;
        // A Markdown table's rows are read, not clicked: no hover
        // highlight (GPUI Kit gives every table one from this color).
        t.table_hover = gpui::transparent_black();
    });
    apply_theme_text_size(TextSize::global(cx), cx);
}

#[cfg(test)]
mod tests {
    use super::{TextScale, TextSize, installed};

    #[test]
    fn only_installed_fonts_are_used() {
        let families = ["Lato".to_owned(), "Menlo".to_owned()];
        assert_eq!(installed(Some("Lato"), &families).as_deref(), Some("Lato"));
        assert_eq!(installed(Some("Gone"), &families), None);
        assert_eq!(installed(None, &families), None);
        // Before the families are listed.
        assert_eq!(installed(Some("Lato"), &[]), None);
    }

    #[test]
    fn text_scale_takes_only_its_steps() {
        assert_eq!(TextScale::default(), TextScale(100));
        assert_eq!(TextScale::valid(Some(135)), TextScale(135));
        assert_eq!(TextScale::valid(Some(105)), TextScale(100));
        assert_eq!(TextScale::valid(Some(0)), TextScale(100));
        assert_eq!(TextScale::valid(None), TextScale(100));
        assert!((TextScale(150).factor() - 1.5).abs() < 1e-6);
    }

    /// The Mac's sizes are the type scale's points.
    #[cfg(not(target_os = "ios"))]
    #[test]
    fn mac_sizes_are_the_points() {
        use super::{base_text_size, control_text_size, text_metrics, type_size};
        use babysit_app_core::ui::TextStyle;
        use gpui::FontWeight as W;
        let roles = [
            (TextStyle::LargeTitle, 26., W::BOLD, false),
            (TextStyle::Title, 13., W::SEMIBOLD, false),
            (TextStyle::Headline, 11., W::SEMIBOLD, false),
            (TextStyle::Body, 13., W::NORMAL, false),
            (TextStyle::Secondary, 13., W::NORMAL, false),
            (TextStyle::Error, 13., W::NORMAL, false),
            (TextStyle::Caption, 11., W::NORMAL, false),
            (TextStyle::Tertiary, 11., W::NORMAL, false),
            (TextStyle::Numeric, 11., W::NORMAL, false),
            (TextStyle::Code, 12., W::NORMAL, true),
            (TextStyle::CodeSecondary, 12., W::NORMAL, true),
            (TextStyle::CodeTertiary, 12., W::NORMAL, true),
            (TextStyle::CodeError, 12., W::NORMAL, true),
            (TextStyle::Diff, 12., W::NORMAL, true),
            (TextStyle::CodeStrong, 12., W::SEMIBOLD, true),
        ];
        for (role, size, weight, mono) in roles {
            assert_eq!(text_metrics(role), (size, weight, mono), "{role:?}");
        }
        assert!((control_text_size(1.5) - 19.5).abs() < 1e-6);
        assert!((base_text_size(2.) - 26.).abs() < 1e-6);
        assert!((type_size(14.) - 14.).abs() < 1e-6);
    }

    #[test]
    fn text_size_scales_every_role() {
        assert!((TextSize(26.).scale() - 2.).abs() < 1e-6);
    }
}

#[cfg(test)]
mod theme_tests {
    use super::{Accent, Palette, PluginTheme, rgba_hsla, syntax_role};

    #[test]
    fn every_color_a_plugin_can_name_is_one_of_the_palette() {
        use babysit_app_core::ui::script::COLORS;
        let mut theme = PluginTheme::default();
        for name in COLORS {
            let mut p = Palette::new(true, Accent::Blue);
            assert!(
                p.named(name).is_some() || syntax_role(name).is_some(),
                "{name}"
            );
            theme.dark.insert(name.to_string(), 0x11223380);
        }
        let p = Palette::new(true, Accent::Blue).themed(&theme, true);
        assert_eq!(p.accent, rgba_hsla(0x11223380));
        assert_eq!(p.syntax(crate::syntax::Role::Type), rgba_hsla(0x11223380));
        let light = Palette::new(false, Accent::Blue);
        assert_eq!(light.themed(&theme, false).accent, light.accent);
    }
}
