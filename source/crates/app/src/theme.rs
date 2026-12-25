//! Bundled named-color theming.
//!
//! Every colour literal the app's CSS rules use is a `lookout-*` named
//! colour defined in `data/themes/base.css`, overridable by the bundled
//! flat-token themes (`flat-dark.css`, `flat-light.css`) and by a custom
//! accent colour. [`ThemeManager`] concatenates base + theme + accent into a
//! single display-level `CssProvider` at APPLICATION priority and reloads it
//! whenever the selection changes, so switching themes is live.
//!
//! The theme also decides the app's light/dark scheme, so surfaces, text and
//! symbolic icons always agree: Flat Dark and Flat Light force theirs on
//! libadwaita, and System follows the desktop, using the flat palette that
//! matches and swapping it when the desktop switches.
//!
//! The bundled CSS is read from the GResource bundle, with `include_str!`
//! fallbacks so dev builds without `glib-compile-resources` still get the
//! themes (same best-effort pattern as the bundled backgrounds).

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::RefCell;

use gtk::gdk;

/// Theme ids as stored in GSettings `theme-id`; also the file names under
/// `data/themes/` (with `.css` appended) except `system`, which uses the flat
/// theme matching the desktop. In UI order (Config → Appearance → "Theme").
pub const THEMES: [&str; 3] = ["system", "flat-dark", "flat-light"];

/// The default theme, and the fallback for an unknown stored id.
pub const DEFAULT_THEME: &str = "system";

/// The GSettings key names (mirrored in `settings.rs` constants).
pub const THEME_ID_KEY: &str = "theme-id";
pub const ACCENT_COLOR_KEY: &str = "accent-color";

/// `include_str!` fallbacks: used only when the compiled GResource bundle
/// isn't available (missing `glib-compile-resources` at build time).
static BASE_CSS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/themes/base.css"));
static FLAT_DARK_CSS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/themes/flat-dark.css"));
static FLAT_LIGHT_CSS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/themes/flat-light.css"));

/// Holds the one display-level provider the whole theme stack lives in.
/// Created once in `build_window` before any other provider registers, so
/// the app's rule providers (also APPLICATION priority) can reference the
/// tokens here without ever being shadowed by them.
pub struct ThemeManager {
    provider: gtk::CssProvider,
    /// The theme id and accent in force, for reloading when the desktop
    /// switches between light and dark.
    current: RefCell<(String, String)>,
}

impl ThemeManager {
    /// Creates the provider, applies the default theme, and registers it on
    /// the default display (a no-op when GTK has no display).
    pub fn install() -> std::rc::Rc<ThemeManager> {
        let manager = std::rc::Rc::new(ThemeManager {
            provider: gtk::CssProvider::new(),
            current: RefCell::default(),
        });
        let weak = std::rc::Rc::downgrade(&manager);
        adw::StyleManager::default().connect_dark_notify(move |_| {
            if let Some(manager) = weak.upgrade() {
                manager.reload();
            }
        });
        manager.apply(DEFAULT_THEME, None);
        if let Some(display) = gtk::gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &manager.provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        manager
    }

    /// Puts a theme and accent in force: sets the app's light/dark scheme,
    /// then loads the matching colours.
    pub fn apply(&self, theme_id: &str, accent: Option<&str>) {
        *self.current.borrow_mut() = (theme_id.to_string(), accent.unwrap_or_default().to_string());
        // Changing the scheme can emit `dark` and reload straight away; the
        // reload below still covers the cases where it doesn't.
        adw::StyleManager::default().set_color_scheme(color_scheme(theme_id));
        self.reload();
    }

    /// Reloads the stack: `base.css`, then the palette for the theme and
    /// scheme in force, then the custom accent when one is set.
    fn reload(&self) {
        let (theme_id, accent) = self.current.borrow().clone();
        let mut css = bundled_css("base.css");
        css.push('\n');
        css.push_str(&bundled_css(palette_file(&theme_id, adw::StyleManager::default().is_dark())));
        if !accent.is_empty() {
            css.push('\n');
            css.push_str(&accent_css(&accent));
        }
        self.provider.load_from_string(&css);
    }
}

/// The libadwaita scheme a theme asks for. Unknown ids follow the desktop,
/// like the default theme.
fn color_scheme(theme_id: &str) -> adw::ColorScheme {
    match theme_id {
        "flat-dark" => adw::ColorScheme::ForceDark,
        "flat-light" => adw::ColorScheme::ForceLight,
        _ => adw::ColorScheme::Default,
    }
}

/// The palette loaded over `base.css`: a flat theme's own, or for System the
/// one matching the scheme in force.
fn palette_file(theme_id: &str, dark: bool) -> &'static str {
    match (theme_id, dark) {
        ("flat-dark", _) => "flat-dark.css",
        ("flat-light", _) => "flat-light.css",
        (_, true) => "flat-dark.css",
        (_, false) => "flat-light.css",
    }
}

/// Moves a saved `flat-dark` to `system`, once. Earlier versions wrote
/// `flat-dark` at every startup whether or not it had been chosen, so the
/// saved value doesn't tell a choice from the old default. Picking Flat Dark
/// after this has run is kept.
pub fn migrate_saved_theme(settings: &crate::settings::SettingsStore) {
    if settings.get_bool(crate::settings::THEME_SYSTEM_MIGRATED) {
        return;
    }
    if settings.get_string(THEME_ID_KEY) == "flat-dark" {
        settings.set_string(THEME_ID_KEY, DEFAULT_THEME);
    }
    settings.set_bool(crate::settings::THEME_SYSTEM_MIGRATED, true);
}

/// A theme file's contents: the GResource copy when the bundle is live,
/// otherwise the `include_str!` constant. Unknown names yield an empty string.
fn bundled_css(name: &str) -> String {
    let path = format!("/io/github/gavindi/Lookout/themes/{name}");
    if let Some(bytes) = crate::resources::bytes(&path) {
        return String::from_utf8_lossy(bytes.as_ref()).into_owned();
    }
    match name {
        "base.css" => BASE_CSS.to_string(),
        "flat-dark.css" => FLAT_DARK_CSS.to_string(),
        "flat-light.css" => FLAT_LIGHT_CSS.to_string(),
        _ => String::new(),
    }
}

/// The accent override: redefines the whole accent family so widgets that
/// derive from `accent_bg_color`/`accent_hover_color`/`accent_active_color`
/// follow the picker too, not just text drawn with `@accent_color`. Applied
/// at APPLICATION priority, so it beats the libadwaita theme's own accent
/// definitions. The `shade()` factors are a scheme-neutral approximation of
/// the theme's light/dark accents.
fn accent_css(hex: &str) -> String {
    format!(
        "/* Custom accent (Config → Appearance) */\n\
         @define-color accent_color {hex};\n\
         @define-color accent_bg_color shade({hex}, 0.9);\n\
         @define-color accent_fg_color white;\n\
         @define-color accent_hover_color shade({hex}, 0.95);\n\
         @define-color accent_active_color shade({hex}, 0.8);\n"
    )
}

/// Parses a stored accent (`accent-color` GSettings value: a CSS colour
/// string as `gdk::RGBA::to_str` produces, or empty = follow system).
pub fn accent_rgba(stored: &str) -> Option<gdk::RGBA> {
    if stored.is_empty() {
        return None;
    }
    gdk::RGBA::parse(stored).ok()
}

/// The storage form of a picked accent, for the `accent-color` GSettings key.
pub fn rgba_to_stored(rgba: &gdk::RGBA) -> String {
    rgba.to_str().to_string()
}

/// Index of a theme id in [`THEMES`] (for the config `ComboRow`); unknown
/// ids fall back to the default theme's index.
pub fn theme_index(theme_id: &str) -> u32 {
    let default = THEMES.iter().position(|t| *t == DEFAULT_THEME).unwrap_or(0);
    THEMES.iter().position(|t| *t == theme_id).unwrap_or(default) as u32
}

/// Theme id at a [`THEMES`] index (from the config `ComboRow`); out-of-range
/// indexes fall back to the default theme.
pub fn theme_at(index: u32) -> &'static str {
    THEMES.get(index as usize).copied().unwrap_or(DEFAULT_THEME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::*;

    /// GTK's display-dependent tests can only run when the host has a display
    /// AND this test's thread is the one that initialized GTK - `gtk::init()`
    /// panics (it doesn't return an error) if another test thread got there
    /// first, so the suite skips instead of failing on whichever thread the
    /// harness happened to use. Same self-skipping convention as
    /// `calendar_view.rs`'s display tests, routed through the shared
    /// `gtk_test::gtk_ready` lock that serialises the init itself.
    fn gtk_ok() -> bool {
        crate::gtk_test::gtk_ready()
    }

    #[test]
    fn theme_index_maps_ids_to_row_positions() {
        assert_eq!(theme_index("system"), 0);
        assert_eq!(theme_index("flat-dark"), 1);
        assert_eq!(theme_index("flat-light"), 2);
        assert_eq!(theme_at(0), "system");
        assert_eq!(theme_at(1), "flat-dark");
        assert_eq!(theme_at(2), "flat-light");
        assert_eq!(theme_index("no-such-theme"), 0, "unknown ids land on the default");
        assert_eq!(theme_at(99), DEFAULT_THEME, "out-of-range indexes land on the default");
    }

    #[test]
    fn accent_storage_round_trips() {
        // Byte-exact values: the stored string is 8-bit quantized.
        let rgba = gdk::RGBA::new(0.2, 0.4, 0.8, 1.0);
        let stored = rgba_to_stored(&rgba);
        let parsed = accent_rgba(&stored).expect("stored accent should parse back");
        assert!((parsed.red() - 0.2).abs() < 0.001);
        assert!((parsed.green() - 0.4).abs() < 0.001);
        assert!((parsed.blue() - 0.8).abs() < 0.001);
        assert!(accent_rgba("").is_none(), "empty accent means follow the system");
        assert!(accent_rgba("not-a-colour").is_none(), "garbage accent is ignored");
    }

    #[test]
    fn bundled_css_falls_back_without_a_bundle() {
        assert!(bundled_css("base.css").contains("lookout-pane-bg"));
        assert!(bundled_css("flat-dark.css").contains("lookout-unread"));
        assert!(bundled_css("flat-light.css").contains("lookout-pane-bg"));
        assert!(bundled_css("flat-light.css").contains("alpha(@theme_bg_color, 0.5)"));
        assert!(bundled_css("no-such.css").is_empty());
    }

    #[test]
    fn theme_stack_parses_as_valid_gtk_css() {
        // `load_from_string` swallows parse errors (logging them to GLib), so
        // assert on `to_str()`: a provider that failed to parse the rules
        // round-trips to an empty string. Skipped when the test host
        // has no display (or GTK belongs to another thread).
        if !gtk_ok() {
            return;
        }
        let manager = ThemeManager::install();
        for theme in THEMES {
            manager.apply(theme, None);
            assert!(!manager.provider.to_str().is_empty(), "{theme} theme did not parse");
        }
        manager.apply(DEFAULT_THEME, Some("rgb(53,132,228)"));
        let css = manager.provider.to_str();
        assert!(!css.is_empty(), "accent-carrying theme did not parse");
    }

    #[test]
    fn theme_stack_resolves_on_widget_style_contexts() {
        // The app's rules reference `@lookout-*` tokens defined only in the
        // theme provider, and a user-picked accent must beat libadwaita's on
        // real widgets. Uses the deprecated GtkStyleContext lookup because
        // gtk4-rs 0.11 does not wrap gtk_widget_css_lookup_color; skipped
        // when the test host has no display (or GTK belongs to another
        // thread).
        if !gtk_ok() {
            return;
        }
        let manager = ThemeManager::install();
        manager.apply("flat-dark", None);
        let window = gtk::Window::builder().default_width(40).default_height(40).build();
        let button = gtk::ToggleButton::new();
        window.set_child(Some(&button));
        window.present();
        for _ in 0..10 {
            while gtk::glib::MainContext::default().iteration(false) {}
        }
        use gtk::glib::prelude::Cast;
        use gtk::glib::translate::ToGlibPtr;
        let widget = button.upcast_ref::<gtk::Widget>();
        let context = unsafe { gtk::ffi::gtk_widget_get_style_context(widget.to_glib_none().0) };
        assert!(!context.is_null(), "no style context for the button");

        let mut color = gtk::gdk::ffi::GdkRGBA {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 0.0,
        };
        let resolved = unsafe { gtk::ffi::gtk_style_context_lookup_color(context, c"lookout-unread".as_ptr(), &mut color) };
        assert!(resolved != 0, "lookout-unread did not resolve on the widget's style context");
        assert!((color.red - 0x4d_u32 as f32 / 255.0).abs() < 0.01, "flat-dark unread red = {}", color.red);
        assert!((color.green - 0x9d_u32 as f32 / 255.0).abs() < 0.01, "flat-dark unread green = {}", color.green);
        assert!((color.blue - 0xff_u32 as f32 / 255.0).abs() < 0.01, "flat-dark unread blue = {}", color.blue);

        manager.apply(DEFAULT_THEME, Some("rgb(18,52,86)"));
        let mut accent = gtk::gdk::ffi::GdkRGBA {
            red: 0.0,
            green: 0.0,
            blue: 0.0,
            alpha: 0.0,
        };
        let resolved = unsafe { gtk::ffi::gtk_style_context_lookup_color(context, c"accent_color".as_ptr(), &mut accent) };
        assert!(resolved != 0, "accent_color did not resolve on the widget's style context");
        assert!((accent.red - 18.0_f32 / 255.0).abs() < 0.01, "accent red = {}", accent.red);
        assert!((accent.green - 52.0_f32 / 255.0).abs() < 0.01, "accent green = {}", accent.green);
        assert!((accent.blue - 86.0_f32 / 255.0).abs() < 0.01, "accent blue = {}", accent.blue);
    }

    #[test]
    fn saved_flat_dark_moves_to_system_once() {
        let store = crate::settings::resolve();
        store.set_string(THEME_ID_KEY, "flat-dark");
        migrate_saved_theme(&store);
        assert_eq!(store.get_string(THEME_ID_KEY), "system");
        // Chosen after the move: kept.
        store.set_string(THEME_ID_KEY, "flat-dark");
        migrate_saved_theme(&store);
        assert_eq!(store.get_string(THEME_ID_KEY), "flat-dark");

        let store = crate::settings::resolve();
        store.set_string(THEME_ID_KEY, "flat-light");
        migrate_saved_theme(&store);
        assert_eq!(store.get_string(THEME_ID_KEY), "flat-light", "a choice that was never the default stays");
    }

    #[test]
    fn palette_matches_the_scheme() {
        assert_eq!(color_scheme("system"), adw::ColorScheme::Default);
        assert_eq!(color_scheme("flat-dark"), adw::ColorScheme::ForceDark);
        assert_eq!(color_scheme("flat-light"), adw::ColorScheme::ForceLight);
        assert_eq!(palette_file("system", true), "flat-dark.css");
        assert_eq!(palette_file("system", false), "flat-light.css");
    }

    fn settle() {
        for _ in 0..10 {
            while gtk::glib::MainContext::default().iteration(false) {}
        }
    }

    /// `top` painted over the opaque `under`.
    fn over(top: gdk::RGBA, under: gdk::RGBA) -> gdk::RGBA {
        let mix = |t: f32, u: f32| t * top.alpha() + u * (1.0 - top.alpha());
        gdk::RGBA::new(mix(top.red(), under.red()), mix(top.green(), under.green()), mix(top.blue(), under.blue()), 1.0)
    }

    fn luminance(c: gdk::RGBA) -> f32 {
        let lin = |v: f32| if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) };
        0.2126 * lin(c.red()) + 0.7152 * lin(c.green()) + 0.0722 * lin(c.blue())
    }

    /// WCAG contrast of `ink` drawn on the opaque `paper`.
    fn contrast(ink: gdk::RGBA, paper: gdk::RGBA) -> f32 {
        let (a, b) = (luminance(over(ink, paper)), luminance(paper));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    /// A symbolic icon that is all "warning" colour, like the coloured part of
    /// some stock icons.
    fn status_icon() -> gtk::gio::FileIcon {
        let path = std::env::temp_dir().join(format!("lookout-status-{}-symbolic.svg", std::process::id()));
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><path class="warning" fill="orange" d="M0 0h16v16H0z"/></svg>"#;
        std::fs::write(&path, svg).expect("write the test icon");
        gtk::gio::FileIcon::new(&gtk::gio::File::for_path(path))
    }

    #[test]
    #[allow(deprecated)]
    fn panes_text_and_ribbon_agree_with_the_scheme() {
        if !gtk_ok() {
            return;
        }
        adw::init().expect("libadwaita");
        crate::style::install();
        let manager = ThemeManager::install();
        // A ribbon strip with a button, and a popover opened from it holding
        // a control that overflowed into More.
        let strip = gtk::Box::builder().css_classes(["window-icon-toolbar-background"]).build();
        let icon = gtk::Image::from_icon_name("mail-send-symbolic");
        let button = gtk::Button::builder().child(&icon).css_classes(["flat", "ribbon-control"]).build();
        let warning = gtk::Image::builder().gicon(&status_icon()).pixel_size(16).build();
        strip.append(&warning);
        let in_popover = gtk::Image::from_icon_name("mail-send-symbolic");
        let popover = gtk::Popover::builder().child(&in_popover).build();
        let menu = gtk::MenuButton::builder().popover(&popover).build();
        strip.append(&button);
        strip.append(&menu);
        let pane = gtk::Label::new(Some("pane"));
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let band = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["window-toolbars-background"])
            .build();
        let tab = gtk::ToggleButton::builder().label("View").css_classes(["flat", "ribbon-tab"]).build();
        let selected_tab = gtk::ToggleButton::builder().label("Home").active(true).css_classes(["flat", "ribbon-tab"]).build();
        band.append(&tab);
        band.append(&selected_tab);
        band.append(&strip);
        root.append(&band);
        root.append(&pane);
        let window = adw::Window::builder().content(&root).build();
        window.present();

        let renderer = gtk::gsk::CairoRenderer::new();
        renderer.realize_for_display(&gdk::Display::default().unwrap()).expect("cairo renderer");
        let check = |theme: &str, dark: bool| {
            settle();
            assert_eq!(adw::StyleManager::default().is_dark(), dark, "{theme}");
            let context = pane.style_context();
            let token = |name: &str| context.lookup_color(name).unwrap_or_else(|| panic!("{name} did not resolve"));
            let backdrop = token("lookout-dim");
            let pane_alpha = token("lookout-pane-bg").alpha();
            assert!((pane_alpha - 0.5).abs() < 0.01, "{theme} (dark: {dark}): pane opacity is {pane_alpha}");
            let paper = over(token("lookout-pane-bg"), backdrop);
            assert_eq!(luminance(paper) < 0.2, dark, "{theme}: pane is {paper}");
            // The menu bar and ribbon frame follow the scheme, and the labels stay readable;
            // the selected tab matches the grey strip.
            let band = token("lookout-toolbar-band");
            assert_eq!(luminance(band) < 0.2, dark, "{theme}: menu bar is {band}");
            assert!(contrast(tab.color(), band) >= 7.0, "{theme}: ribbon tab is {}", tab.color());
            assert!(
                contrast(selected_tab.color(), token("lookout-icon-toolbar-bg")) >= 7.0,
                "{theme}: selected tab is {}",
                selected_tab.color()
            );
            for ink in [
                "lookout-muted",
                "lookout-preview",
                "lookout-column-header-fg",
                "lookout-subject",
                "lookout-unread",
                "lookout-task-overdue",
                "theme_fg_color",
            ] {
                let ratio = contrast(token(ink), paper);
                eprintln!("{theme} dark={dark} {ink}: {ratio:.2}");
                assert!(ratio >= 4.5, "{theme} (dark: {dark}): {ink} is only {ratio:.2}:1 on the panes");
            }
            // The ribbon strip never changes: grey with light icons.
            let strip_bg = token("lookout-icon-toolbar-bg");
            assert_eq!(strip_bg, gdk::RGBA::parse("#2e2e32").unwrap(), "{theme}");
            // An icon's own status-coloured parts don't change either.
            // Let any style transition end, then drop the drawing GTK cached.
            for _ in 0..15 {
                settle();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            warning.queue_draw();
            strip.measure(gtk::Orientation::Horizontal, -1);
            strip.measure(gtk::Orientation::Vertical, 400);
            strip.allocate(400, 60, -1, None);
            let snapshot = gtk::Snapshot::new();
            strip.snapshot_child(&warning, &snapshot);
            let texture = renderer.render_texture(snapshot.to_node().expect("the status icon draws"), None);
            let mut pixel = vec![0u8; (texture.width() * texture.height() * 4) as usize];
            texture.download(&mut pixel, texture.width() as usize * 4);
            let centre = (texture.height() / 2 * texture.width() + texture.width() / 2) as usize * 4;
            assert_eq!(&pixel[centre..centre + 3], &[0x52, 0xc3, 0xff], "{theme} (dark: {dark}): BGR of the ribbon's warning icon");
            assert!(contrast(icon.color(), strip_bg) >= 7.0, "{theme}: ribbon icon is {}", icon.color());
            assert_eq!(luminance(in_popover.color()) > 0.5, dark, "{theme}: popover icon is {}", in_popover.color());
        };
        manager.apply("flat-dark", None);
        check("flat-dark", true);
        manager.apply("flat-light", None);
        check("flat-light", false);
        // System follows the scheme in force, and swaps when it changes.
        manager.apply("system", None);
        for (scheme, dark) in [(adw::ColorScheme::ForceDark, true), (adw::ColorScheme::ForceLight, false)] {
            adw::StyleManager::default().set_color_scheme(scheme);
            check("system", dark);
        }
        renderer.unrealize();
        window.destroy();
    }

    #[test]
    fn bundled_symbolic_icons_take_the_text_colour() {
        // Rendered through a Cairo renderer in a colour none of the artwork
        // contains, so any pixel left in the artwork's own colour shows up.
        if !gtk_ok() {
            return;
        }
        let display = gdk::Display::default().unwrap();
        crate::resources::register(&display);
        let theme = gtk::IconTheme::for_display(&display);
        let renderer = gtk::gsk::CairoRenderer::new();
        renderer.realize_for_display(&display).expect("cairo renderer");
        for name in [
            "popout1",
            "popin1",
            "pinned-1",
            "unpinned-1",
            "signature-1",
            "empty-bird-1",
            "no-favourite-contacts",
            "no-contact-groups",
        ] {
            let name = format!("{name}-symbolic");
            if !theme.has_icon(&name) {
                eprintln!("skipping {name}: no compiled bundle");
                continue;
            }
            let icon = theme.lookup_icon(&name, &[], 64, 1, gtk::TextDirection::Ltr, gtk::IconLookupFlags::FORCE_SYMBOLIC);
            let snapshot = gtk::Snapshot::new();
            let red = gdk::RGBA::new(1.0, 0.0, 0.0, 1.0);
            icon.snapshot_symbolic(&snapshot, 64.0, 64.0, &[red, red, red, red]);
            let node = snapshot.to_node().unwrap_or_else(|| panic!("{name} drew nothing"));
            let texture = renderer.render_texture(&node, Some(&gtk::graphene::Rect::new(0.0, 0.0, 64.0, 64.0)));
            let mut pixels = vec![0u8; 64 * 64 * 4];
            texture.download(&mut pixels, 64 * 4);
            // Premultiplied BGRA.
            let inked = pixels.chunks(4).filter(|p| p[3] > 0).count();
            eprintln!("{name}: {inked} inked pixels");
            assert!((100..3600).contains(&inked), "{name}: {inked} of 4096 pixels inked");
            assert!(pixels.chunks(4).all(|p| p[0] < 8 && p[1] < 8), "{name} kept some of its own colour");
        }
        renderer.unrealize();
    }
}
