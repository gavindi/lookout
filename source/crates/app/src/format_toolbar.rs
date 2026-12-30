//! The rich editor's formatting controls (OUTLOOK_PARITY.md C-01): the
//! clipboard, character and paragraph commands the composer lays out as
//! ribbon groups and the signature and template editors as a compact strip.
//!
//! A control only calls a function of the page script (`compose_editor.js`),
//! and the script reports the formatting at the cursor back, which
//! [`FormatControls::show`] draws. Showing a state never applies it again:
//! buttons act on `clicked`, menu items on `activate`, and the two dropdowns
//! are guarded by [`Shared::syncing`].

/// Copyright (C) <2026>  <Gavin Graham & Contributors>
/// Software released under the GPL3 license
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use serde::Deserialize;
use webkit::prelude::*;

use crate::context_menu::{build_action_group, ActionSpec};
use crate::ribbon::RibbonIcon;

const SCRIPT: &str = include_str!("compose_editor.js");
/// The script's own world: nothing in a quoted or pasted message shares it.
pub(crate) const SCRIPT_WORLD: &str = "lookout-editor";
const SCRIPT_HANDLER: &str = "lookoutEditor";

/// The namespace of the formatting menus' actions.
const ACTIONS: &str = "format";

/// The generic families lead the font list; every computer has them.
const GENERIC_FONTS: [(&str, &str); 4] = [("Sans-serif", "sans-serif"), ("Serif", "serif"), ("Monospace", "monospace"), ("Cursive", "cursive")];

/// Outlook's sizes, in points.
const FONT_SIZES: [f64; 17] = [8.0, 9.0, 10.0, 10.5, 11.0, 12.0, 14.0, 16.0, 18.0, 20.0, 22.0, 24.0, 26.0, 28.0, 36.0, 48.0, 72.0];

const HIGHLIGHTS: [(&str, &str); 15] = [
    ("Yellow", "#ffff00"),
    ("Bright green", "#00ff00"),
    ("Turquoise", "#00ffff"),
    ("Pink", "#ff00ff"),
    ("Blue", "#0000ff"),
    ("Red", "#ff0000"),
    ("Dark blue", "#000080"),
    ("Teal", "#008080"),
    ("Green", "#008000"),
    ("Violet", "#800080"),
    ("Dark red", "#800000"),
    ("Dark yellow", "#808000"),
    ("Dark grey", "#808080"),
    ("Light grey", "#c0c0c0"),
    ("Black", "#000000"),
];

const TEXT_COLORS: [(&str, &str); 15] = [
    ("Black", "#000000"),
    ("Dark grey", "#444444"),
    ("Grey", "#808080"),
    ("Dark red", "#800000"),
    ("Red", "#ff0000"),
    ("Orange", "#ed7d31"),
    ("Gold", "#ffc000"),
    ("Green", "#00b050"),
    ("Dark green", "#385723"),
    ("Teal", "#008080"),
    ("Light blue", "#00b0f0"),
    ("Blue", "#0070c0"),
    ("Dark blue", "#002060"),
    ("Purple", "#7030a0"),
    ("Pink", "#ff00ff"),
];

/// Menu entries: label and action target.
const STYLES: [(&str, &str); 5] = [("Normal", "p"), ("Heading 1", "h1"), ("Heading 2", "h2"), ("Heading 3", "h3"), ("Code", "pre")];
const ALIGNMENTS: [(&str, &str); 4] = [("Align left", "left"), ("Centre", "center"), ("Align right", "right"), ("Justify", "justify")];
const LINE_SPACINGS: [(&str, &str); 4] = [("1.0", "1"), ("1.15", "1.15"), ("1.5", "1.5"), ("2.0", "2")];
const DIRECTIONS: [(&str, &str); 2] = [("Left to right", "ltr"), ("Right to left", "rtl")];
const CASES: [(&str, &str); 4] = [
    ("Sentence case", "sentence"),
    ("lowercase", "lower"),
    ("UPPERCASE", "upper"),
    ("Capitalise Each Word", "title"),
];
const PASTES: [(&str, &str); 3] = [("Keep source formatting", "keep"), ("Merge formatting", "merge"), ("Keep text only", "text")];

/// The formatting at the cursor, as the page script reports it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct FormatState {
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    superscript: bool,
    subscript: bool,
    bullets: bool,
    numbering: bool,
    quote: bool,
    align: String,
    block: String,
    /// `None` for the font's own spacing.
    line_height: Option<f64>,
    direction: String,
    /// The CSS font stack.
    font_family: String,
    size_pt: f64,
    /// The format painter is waiting for a selection.
    painting: bool,
    can_undo: bool,
    can_redo: bool,
}

impl Default for FormatState {
    fn default() -> Self {
        FormatState {
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            superscript: false,
            subscript: false,
            bullets: false,
            numbering: false,
            quote: false,
            align: "left".into(),
            block: "p".into(),
            line_height: None,
            direction: "ltr".into(),
            font_family: "sans-serif".into(),
            size_pt: 12.0,
            painting: false,
            can_undo: false,
            can_redo: false,
        }
    }
}

fn parse_state(json: &str) -> Option<FormatState> {
    serde_json::from_str(json).ok()
}

/// The name the font box shows for a CSS font stack: its first family.
fn font_label(stack: &str) -> String {
    let first = stack.split(',').next().unwrap_or_default().trim().trim_matches(['"', '\'']);
    match first.to_ascii_lowercase().as_str() {
        "" | "system-ui" | "-webkit-standard" => GENERIC_FONTS[0].0.to_string(),
        lower => GENERIC_FONTS
            .iter()
            .find(|(_, css)| *css == lower)
            .map(|(label, _)| label.to_string())
            .unwrap_or_else(|| first.to_string()),
    }
}

/// The CSS stack for a chosen family. The recipient may not have the font, so
/// it ends in a generic one.
fn font_stack(label: &str, monospace: bool) -> String {
    if let Some((_, css)) = GENERIC_FONTS.iter().find(|(generic, _)| *generic == label) {
        return css.to_string();
    }
    let name = label.replace(['"', '\\', ';'], "");
    format!("\"{name}\", {}", if monospace { "monospace" } else { "sans-serif" })
}

fn size_label(pt: f64) -> String {
    let rounded = (pt * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.1}")
    }
}

/// The line-spacing entry for a computed line height.
fn spacing_target(line_height: Option<f64>) -> String {
    let height = line_height.unwrap_or(1.0);
    LINE_SPACINGS
        .iter()
        .find(|(_, target)| target.parse::<f64>().is_ok_and(|value| (value - height).abs() < 0.02))
        .map(|(_, target)| target.to_string())
        .unwrap_or_default()
}

fn alignment_icon(align: &str) -> &'static str {
    match align {
        "center" => "format-justify-center-symbolic",
        "right" => "format-justify-right-symbolic",
        "justify" => "format-justify-fill-symbolic",
        _ => "format-justify-left-symbolic",
    }
}

fn hex(rgba: &gtk::gdk::RGBA) -> String {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", channel(rgba.red()), channel(rgba.green()), channel(rgba.blue()))
}

/// The installed font families, listed once and shared by every editor.
struct Fonts {
    names: gtk::StringList,
    monospace: BTreeSet<String>,
}

fn installed_fonts(context: &gtk::pango::Context) -> Rc<Fonts> {
    thread_local! {
        static FONTS: RefCell<Option<Rc<Fonts>>> = const { RefCell::new(None) };
    }
    FONTS.with(|slot| {
        slot.borrow_mut()
            .get_or_insert_with(|| {
                let mut families: Vec<(String, bool)> = context
                    .list_families()
                    .into_iter()
                    .map(|family| (family.name().to_string(), family.is_monospace()))
                    // Fontconfig's own aliases for the generic families.
                    .filter(|(name, _)| !["sans", "sans-serif", "serif", "monospace", "cursive", "system-ui"].contains(&name.to_lowercase().as_str()))
                    .collect();
                families.sort_by_key(|(name, _)| name.to_lowercase());
                families.dedup_by(|a, b| a.0 == b.0);
                let names: Vec<&str> = GENERIC_FONTS
                    .iter()
                    .map(|(label, _)| *label)
                    .chain(families.iter().map(|(name, _)| name.as_str()))
                    .collect();
                Rc::new(Fonts {
                    names: gtk::StringList::new(&names),
                    monospace: families.iter().filter(|(_, monospace)| *monospace).map(|(name, _)| name.clone()).collect(),
                })
            })
            .clone()
    })
}

/// A dropdown over a fixed list that can also show a value not in it (a font
/// this computer doesn't have, an odd size) as a temporary last entry.
#[derive(Clone, glib::Downgrade)]
pub struct Picker {
    dropdown: gtk::DropDown,
    extra: gtk::StringList,
}

impl Picker {
    fn new(entries: &gtk::StringList, tooltip: &str, width: i32, search: bool) -> Self {
        let extra = gtk::StringList::new(&[]);
        let lists = gio::ListStore::new::<gio::ListModel>();
        lists.append(entries);
        lists.append(&extra);
        let model = gtk::FlattenListModel::new(Some(lists));
        let dropdown = gtk::DropDown::builder().model(&model).tooltip_text(tooltip).build();
        dropdown.update_property(&[gtk::accessible::Property::Label(tooltip)]);
        dropdown.set_expression(Some(gtk::PropertyExpression::new(gtk::StringObject::static_type(), gtk::Expression::NONE, "string")));
        if search {
            dropdown.set_enable_search(true);
            dropdown.set_search_match_mode(gtk::StringFilterMatchMode::Substring);
        }
        // A fixed width: the ribbon must not shift as the cursor moves.
        dropdown.set_factory(Some(&label_factory(Some(width))));
        dropdown.set_list_factory(Some(&label_factory(None)));
        Picker { dropdown, extra }
    }

    fn position(&self, text: &str) -> Option<u32> {
        let model = self.dropdown.model()?;
        (0..model.n_items()).find(|index| item_text(&model, *index).is_some_and(|item| item.eq_ignore_ascii_case(text)))
    }

    fn show(&self, text: &str) {
        if self.selected().is_some_and(|selected| selected.eq_ignore_ascii_case(text)) {
            return;
        }
        if self.position(text).is_none() {
            self.extra.splice(0, self.extra.n_items(), &[text]);
        }
        if let Some(index) = self.position(text) {
            self.dropdown.set_selected(index);
        }
    }

    fn selected(&self) -> Option<String> {
        self.dropdown.selected_item().and_downcast::<gtk::StringObject>().map(|item| item.string().to_string())
    }
}

fn item_text(model: &gio::ListModel, index: u32) -> Option<String> {
    model.item(index).and_downcast::<gtk::StringObject>().map(|item| item.string().to_string())
}

fn label_factory(width: Option<i32>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let label = gtk::Label::builder().xalign(0.0).build();
        if let Some(width) = width {
            label.set_width_chars(width);
            label.set_max_width_chars(width);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        }
        crate::privacy::mark_ui(&label);
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        if let (Some(label), Some(text)) = (item.child().and_downcast::<gtk::Label>(), item.item().and_downcast::<gtk::StringObject>()) {
            label.set_label(&text.string());
        }
    });
    factory
}

/// Makes the CSS classes for `color` (`#rrggbb`): a swatch filled with it, and
/// an icon whose bar is drawn in it. Each colour is added once.
fn color_classes(color: &str) -> (String, String) {
    thread_local! {
        static COLORS: RefCell<(Option<gtk::CssProvider>, BTreeSet<String>)> = const { RefCell::new((None, BTreeSet::new())) };
    }
    let id = color.trim_start_matches('#').to_string();
    COLORS.with(|slot| {
        let (provider, colors) = &mut *slot.borrow_mut();
        if !colors.insert(id.clone()) {
            return;
        }
        let provider = provider.get_or_insert_with(|| {
            let provider = gtk::CssProvider::new();
            if let Some(display) = gtk::gdk::Display::default() {
                gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
            }
            provider
        });
        let css: String = colors
            .iter()
            .map(|id| format!("button.format-swatch-{id} {{ background: #{id}; }}\n.format-bar-{id} {{ -gtk-icon-palette: warning #{id}; }}\n"))
            .collect();
        provider.load_from_string(&css);
    });
    (format!("format-swatch-{id}"), format!("format-bar-{id}"))
}

/// Shows `color` on a split button's icon, in place of the last one.
fn set_color_bar(button: &adw::SplitButton, color: &str) {
    for class in button.css_classes() {
        if class.starts_with("format-bar-") {
            button.remove_css_class(&class);
        }
    }
    button.add_css_class(&color_classes(color).1);
}

/// What the handlers share. Holds no widget that holds a handler, so it can be
/// kept by all of them.
pub struct Shared {
    /// Set while [`FormatControls::show`] moves the dropdowns.
    syncing: Cell<bool>,
    /// The rich editor is the one in use (not the plain-text one).
    rich: Cell<bool>,
    painting: Cell<bool>,
    alignment_icon: RefCell<Option<RibbonIcon>>,
}

/// The controls that put something into the text; `compose.rs` builds them.
#[derive(Clone, glib::Downgrade)]
pub struct InsertControls {
    pub link: gtk::Button,
    pub emoji: gtk::MenuButton,
    pub horizontal_rule: gtk::Button,
    pub table: gtk::Button,
    pub image: gtk::Button,
}

/// The rich editor's formatting controls, each already wired to its WebView.
#[derive(Clone, glib::Downgrade)]
pub struct FormatControls {
    pub paste: adw::SplitButton,
    pub cut: gtk::Button,
    pub copy: gtk::Button,
    pub painter: gtk::ToggleButton,
    pub undo: gtk::Button,
    pub redo: gtk::Button,
    font_family: Picker,
    font_size: Picker,
    pub change_case: gtk::MenuButton,
    pub clear_formatting: gtk::Button,
    pub bold: gtk::ToggleButton,
    pub italic: gtk::ToggleButton,
    pub underline: gtk::ToggleButton,
    pub strikethrough: gtk::ToggleButton,
    pub highlight: adw::SplitButton,
    pub color: adw::SplitButton,
    pub subscript: gtk::ToggleButton,
    pub superscript: gtk::ToggleButton,
    pub bullets: gtk::ToggleButton,
    pub numbering: gtk::ToggleButton,
    pub outdent: gtk::Button,
    pub indent: gtk::Button,
    pub styles: gtk::MenuButton,
    pub quote: gtk::ToggleButton,
    pub alignment: gtk::MenuButton,
    pub line_spacing: gtk::MenuButton,
    pub direction: gtk::MenuButton,
    pub insert: InsertControls,
    actions: gio::SimpleActionGroup,
    shared: Rc<Shared>,
}

/// The content manager of a rich editor's WebView: it brings the page script.
pub(crate) fn content_manager() -> webkit::UserContentManager {
    let manager = webkit::UserContentManager::new();
    manager.add_script(&webkit::UserScript::for_world(
        SCRIPT,
        webkit::UserContentInjectedFrames::TopFrame,
        webkit::UserScriptInjectionTime::End,
        SCRIPT_WORLD,
        &[],
        &[],
    ));
    manager.register_script_message_handler(SCRIPT_HANDLER, Some(SCRIPT_WORLD));
    manager
}

/// Runs a call on the page script, then hands the keyboard back to the text:
/// a click on the toolbar must not end the typing.
fn call(web_view: &webkit::WebView, function: &str, arguments: &[serde_json::Value]) {
    let arguments: Vec<String> = arguments.iter().map(|argument| argument.to_string()).collect();
    let script = format!("lookoutEditor.{function}({}); undefined;", arguments.join(", "));
    web_view.evaluate_javascript(&script, Some(SCRIPT_WORLD), None, gio::Cancellable::NONE, |result| {
        if let Err(err) = result {
            tracing::debug!(error = %err, "editor command failed");
        }
    });
    web_view.grab_focus();
}

fn paste(web_view: &webkit::WebView, mode: &str) {
    call(web_view, "setPasteMode", &[mode.into()]);
    web_view.execute_editing_command(if mode == "text" { "PasteAsPlainText" } else { "Paste" });
}

/// A `document.execCommand` name, its value, and whether to write a style.
fn command(web_view: &webkit::WebView, name: &str, value: Option<&str>, css: bool) {
    call(web_view, "command", &[name.into(), value.into(), css.into()]);
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    name_control(&button, tooltip);
    button
}

fn name_control(widget: &impl IsA<gtk::Widget>, tooltip: &str) {
    widget.set_tooltip_text(Some(tooltip));
    widget.upcast_ref::<gtk::Widget>().update_property(&[gtk::accessible::Property::Label(tooltip)]);
}

fn command_button(web_view: &Rc<webkit::WebView>, icon: &str, tooltip: &str, name: &'static str) -> gtk::Button {
    let button = icon_button(icon, tooltip);
    let web_view = web_view.clone();
    button.connect_clicked(move |_| command(&web_view, name, None, false));
    button
}

/// A button for one of WebKit's own commands, which a page may not run
/// itself (the clipboard and Undo).
fn native_button(web_view: &Rc<webkit::WebView>, icon: &str, tooltip: &str, name: &'static str) -> gtk::Button {
    let button = icon_button(icon, tooltip);
    let web_view = web_view.clone();
    button.connect_clicked(move |_| {
        web_view.execute_editing_command(name);
        web_view.grab_focus();
    });
    button
}

fn toggle_button(web_view: &Rc<webkit::WebView>, icon: &str, tooltip: &str, action: impl Fn(&webkit::WebView) + 'static) -> gtk::ToggleButton {
    let button = gtk::ToggleButton::builder().icon_name(icon).build();
    name_control(&button, tooltip);
    let web_view = web_view.clone();
    button.connect_clicked(move |_| action(&web_view));
    button
}

fn radio_menu(action: &str, entries: &[(&str, &str)]) -> gio::Menu {
    let menu = gio::Menu::new();
    for (label, target) in entries {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(&format!("{ACTIONS}.{action}")), Some(&target.to_variant()));
        menu.append_item(&item);
    }
    menu
}

fn menu_button(actions: &gio::SimpleActionGroup, icon: &str, tooltip: &str, action: &str, entries: &[(&str, &str)]) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder().icon_name(icon).menu_model(&radio_menu(action, entries)).build();
    name_control(&button, tooltip);
    button.insert_action_group(ACTIONS, Some(actions));
    button
}

/// The highlight and font-colour buttons: the button applies the last colour
/// picked, its menu offers a palette.
fn color_button(
    web_view: &Rc<webkit::WebView>,
    icon: &str,
    tooltip: &str,
    editing_command: &'static str,
    first: &str,
    palette: &[(&str, &str)],
    none: (&str, &'static str),
) -> adw::SplitButton {
    let button = adw::SplitButton::builder().icon_name(icon).dropdown_tooltip(tooltip).build();
    name_control(&button, tooltip);
    set_color_bar(&button, first);
    let last = Rc::new(RefCell::new(first.to_string()));
    {
        let (web_view, last) = (web_view.clone(), last.clone());
        button.connect_clicked(move |_| command(&web_view, editing_command, Some(&last.borrow()), true));
    }
    let pick: Rc<dyn Fn(&str)> = {
        let (web_view, button) = (web_view.clone(), button.downgrade());
        Rc::new(move |color: &str| {
            if let Some(button) = button.upgrade() {
                set_color_bar(&button, color);
            }
            last.replace(color.to_string());
            command(&web_view, editing_command, Some(color), true);
        })
    };
    let popdown = {
        let button = button.downgrade();
        move || {
            if let Some(button) = button.upgrade() {
                button.popdown();
            }
        }
    };

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let none_button = gtk::Button::builder().label(none.0).css_classes(["flat"]).build();
    crate::privacy::mark_ui(&none_button);
    {
        let (web_view, popdown) = (web_view.clone(), popdown.clone());
        none_button.connect_clicked(move |_| {
            popdown();
            command(&web_view, editing_command, Some(none.1), true);
        });
    }
    content.append(&none_button);
    let grid = gtk::Grid::builder().row_spacing(4).column_spacing(4).halign(gtk::Align::Center).build();
    for (index, (name, color)) in palette.iter().enumerate() {
        let swatch = gtk::Button::builder().css_classes(["format-swatch", &color_classes(color).0]).build();
        name_control(&swatch, name);
        let (pick, popdown, color) = (pick.clone(), popdown.clone(), color.to_string());
        swatch.connect_clicked(move |_| {
            popdown();
            pick(&color);
        });
        grid.attach(&swatch, index as i32 % 5, index as i32 / 5, 1, 1);
    }
    content.append(&grid);
    let more = gtk::Button::builder().label("More colours…").css_classes(["flat"]).build();
    crate::privacy::mark_ui(&more);
    {
        let title = tooltip.to_string();
        more.connect_clicked(move |more| {
            let window = more.root().and_downcast::<gtk::Window>();
            popdown();
            let dialog = gtk::ColorDialog::builder().title(title.as_str()).with_alpha(false).build();
            let pick = pick.clone();
            glib::spawn_future_local(async move {
                if let Ok(rgba) = dialog.choose_rgba_future(window.as_ref(), None).await {
                    pick(&hex(&rgba));
                }
            });
        });
    }
    content.append(&more);
    button.set_popover(Some(&gtk::Popover::builder().child(&content).build()));
    button
}

/// Builds the controls for `web_view`, whose content manager is
/// [`content_manager`]'s `manager`.
pub(crate) fn build(web_view: &Rc<webkit::WebView>, manager: &webkit::UserContentManager, insert: InsertControls) -> FormatControls {
    let shared = Rc::new(Shared {
        syncing: Cell::new(false),
        rich: Cell::new(true),
        painting: Cell::new(false),
        alignment_icon: RefCell::new(None),
    });

    let actions = {
        let string = Some(glib::VariantTy::STRING);
        let stateful = |name, initial: &str| ActionSpec::stateful(name, glib::VariantTy::STRING, &initial.to_variant());
        let specs = [
            stateful("style", "p"),
            stateful("align", "left"),
            stateful("spacing", "1"),
            stateful("direction", "ltr"),
            ActionSpec::parameterised("case", glib::VariantTy::STRING),
            ActionSpec::parameterised("paste", glib::VariantTy::STRING),
        ];
        debug_assert!(specs.iter().all(|spec| spec.parameter_type == string));
        let web_view = web_view.clone();
        build_action_group(
            &specs,
            Rc::new(move |name, target| {
                let Some(target) = target.and_then(|target| target.get::<String>()) else { return };
                match name {
                    "style" => command(&web_view, "formatBlock", Some(&target), false),
                    "align" => {
                        let name = match target.as_str() {
                            "center" => "justifyCenter",
                            "right" => "justifyRight",
                            "justify" => "justifyFull",
                            _ => "justifyLeft",
                        };
                        command(&web_view, name, None, false);
                    }
                    "spacing" => call(
                        &web_view,
                        "blockStyle",
                        &["line-height".into(), if target == "1" { "normal" } else { target.as_str() }.into()],
                    ),
                    "direction" => call(&web_view, "blockStyle", &["direction".into(), target.into()]),
                    "case" => call(&web_view, "changeCase", &[target.into()]),
                    _ => paste(&web_view, &target),
                }
            }),
        )
    };

    let paste_button = adw::SplitButton::builder()
        .icon_name("edit-paste-symbolic")
        .dropdown_tooltip("Paste options")
        .menu_model(&radio_menu("paste", &PASTES))
        .build();
    name_control(&paste_button, "Paste");
    paste_button.insert_action_group(ACTIONS, Some(&actions));
    {
        let web_view = web_view.clone();
        paste_button.connect_clicked(move |_| paste(&web_view, "keep"));
    }

    let painter = {
        let last_click: Cell<Option<Instant>> = Cell::new(None);
        let shared = shared.clone();
        toggle_button(web_view, "format-painter-symbolic", "Format painter (double-click to keep it on)", move |web_view| {
            let double = gtk::Settings::default().map_or(400, |settings| settings.gtk_double_click_time());
            let quick = last_click
                .replace(Some(Instant::now()))
                .is_some_and(|last| last.elapsed() < Duration::from_millis(double.max(0) as u64));
            if quick {
                call(web_view, "lockFormat", &[]);
            } else if shared.painting.get() {
                call(web_view, "dropFormat", &[]);
            } else {
                call(web_view, "pickFormat", &[]);
            }
        })
    };

    let fonts = installed_fonts(&web_view.pango_context());
    let font_family = Picker::new(&fonts.names, "Font", 13, true);
    {
        let (web_view, shared, fonts) = (web_view.clone(), shared.clone(), fonts.clone());
        font_family.dropdown.connect_selected_item_notify(move |dropdown| {
            if shared.syncing.get() {
                return;
            }
            if let Some(name) = dropdown.selected_item().and_downcast::<gtk::StringObject>().map(|item| item.string()) {
                command(&web_view, "fontName", Some(&font_stack(&name, fonts.monospace.contains(name.as_str()))), true);
            }
        });
    }
    let sizes: Vec<String> = FONT_SIZES.iter().map(|size| size_label(*size)).collect();
    let sizes: Vec<&str> = sizes.iter().map(String::as_str).collect();
    let font_size = Picker::new(&gtk::StringList::new(&sizes), "Font size", 4, false);
    shared.syncing.set(true);
    font_size.show("12");
    shared.syncing.set(false);
    {
        let (web_view, shared) = (web_view.clone(), shared.clone());
        font_size.dropdown.connect_selected_item_notify(move |dropdown| {
            if shared.syncing.get() {
                return;
            }
            let size = dropdown
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .and_then(|item| item.string().parse::<f64>().ok());
            if let Some(size) = size {
                call(&web_view, "fontSize", &[size.into()]);
            }
        });
    }

    let command_toggle = |icon: &str, tooltip: &str, name: &'static str| toggle_button(web_view, icon, tooltip, move |web_view| command(web_view, name, None, false));
    let controls = FormatControls {
        paste: paste_button,
        cut: native_button(web_view, "edit-cut-symbolic", "Cut", "Cut"),
        copy: native_button(web_view, "edit-copy-symbolic", "Copy", "Copy"),
        painter,
        undo: native_button(web_view, "edit-undo-symbolic", "Undo", "Undo"),
        redo: native_button(web_view, "edit-redo-symbolic", "Redo", "Redo"),
        font_family,
        font_size,
        change_case: menu_button(&actions, "format-text-case-symbolic", "Change case", "case", &CASES),
        clear_formatting: command_button(web_view, "edit-clear-all-symbolic", "Clear formatting", "removeFormat"),
        bold: command_toggle("format-text-bold-symbolic", "Bold", "bold"),
        italic: command_toggle("format-text-italic-symbolic", "Italic", "italic"),
        underline: command_toggle("format-text-underline-symbolic", "Underline", "underline"),
        strikethrough: command_toggle("format-text-strikethrough-symbolic", "Strikethrough", "strikeThrough"),
        highlight: color_button(
            web_view,
            "format-text-highlight-symbolic",
            "Highlight colour",
            "hiliteColor",
            "#ffff00",
            &HIGHLIGHTS,
            ("No highlight", "transparent"),
        ),
        color: color_button(
            web_view,
            "format-text-color-symbolic",
            "Font colour",
            "foreColor",
            "#ff0000",
            &TEXT_COLORS,
            ("Automatic", "#000000"),
        ),
        subscript: command_toggle("format-text-subscript-symbolic", "Subscript", "subscript"),
        superscript: command_toggle("format-text-superscript-symbolic", "Superscript", "superscript"),
        bullets: command_toggle("view-list-bullet-symbolic", "Bulleted list", "insertUnorderedList"),
        numbering: command_toggle("view-list-ordered-symbolic", "Numbered list", "insertOrderedList"),
        outdent: command_button(web_view, "format-indent-less-symbolic", "Decrease indent", "outdent"),
        indent: command_button(web_view, "format-indent-more-symbolic", "Increase indent", "indent"),
        styles: menu_button(&actions, "format-text-styles-symbolic", "Styles", "style", &STYLES),
        quote: toggle_button(web_view, "format-quote-symbolic", "Quote", |web_view| call(web_view, "toggleQuote", &[])),
        alignment: menu_button(&actions, alignment_icon("left"), "Alignment", "align", &ALIGNMENTS),
        line_spacing: menu_button(&actions, "format-line-spacing-symbolic", "Line spacing", "spacing", &LINE_SPACINGS),
        direction: menu_button(&actions, "format-text-direction-ltr-symbolic", "Text direction", "direction", &DIRECTIONS),
        insert,
        actions,
        shared: shared.clone(),
    };

    // The WebView's side only holds the controls weakly: they hold it.
    {
        let weak = glib::clone::Downgrade::downgrade(&controls);
        manager.connect_script_message_received(Some(SCRIPT_HANDLER), move |_, value| {
            let Some(controls) = glib::clone::Upgrade::upgrade(&weak) else { return };
            match parse_state(&value.to_str()) {
                Some(state) if controls.shared.rich.get() => controls.show(&state),
                Some(_) => {}
                None => tracing::debug!("ignoring malformed editor script message"),
            }
        });
    }
    {
        let keys = gtk::EventControllerKey::new();
        // Before WebKit, and before the window's shortcuts.
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let shared = shared.clone();
        keys.connect_key_pressed(move |keys, key, _, modifiers| {
            let Some(web_view) = keys.widget().and_downcast::<webkit::WebView>() else {
                return glib::Propagation::Proceed;
            };
            let modifiers = modifiers & crate::shortcuts::MODIFIER_MASK;
            if key == gtk::gdk::Key::Escape && modifiers.is_empty() && shared.painting.get() {
                call(&web_view, "dropFormat", &[]);
                return glib::Propagation::Stop;
            }
            let paste_text = gtk::gdk::ModifierType::CONTROL_MASK | gtk::gdk::ModifierType::SHIFT_MASK;
            if key.to_lower() == gtk::gdk::Key::v && modifiers == paste_text {
                paste(&web_view, "text");
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        web_view.add_controller(keys);
    }
    controls
}

impl FormatControls {
    pub(crate) fn font_family(&self) -> &gtk::DropDown {
        &self.font_family.dropdown
    }

    pub(crate) fn font_size(&self) -> &gtk::DropDown {
        &self.font_size.dropdown
    }

    /// The ribbon's icon for the Alignment button, which follows the text.
    pub(crate) fn set_alignment_icon(&self, icon: RibbonIcon) {
        self.shared.alignment_icon.replace(Some(icon));
    }

    /// The controls in Outlook's order, in the runs [`Self::strip`] keeps
    /// together.
    fn runs(&self) -> Vec<Vec<gtk::Widget>> {
        let insert = &self.insert;
        vec![
            vec![
                self.paste.clone().upcast(),
                self.cut.clone().upcast(),
                self.copy.clone().upcast(),
                self.painter.clone().upcast(),
                self.undo.clone().upcast(),
                self.redo.clone().upcast(),
            ],
            vec![
                self.font_family().clone().upcast(),
                self.font_size().clone().upcast(),
                self.change_case.clone().upcast(),
                self.clear_formatting.clone().upcast(),
            ],
            vec![
                self.bold.clone().upcast(),
                self.italic.clone().upcast(),
                self.underline.clone().upcast(),
                self.strikethrough.clone().upcast(),
                self.highlight.clone().upcast(),
                self.color.clone().upcast(),
                self.subscript.clone().upcast(),
                self.superscript.clone().upcast(),
            ],
            vec![
                self.bullets.clone().upcast(),
                self.numbering.clone().upcast(),
                self.outdent.clone().upcast(),
                self.indent.clone().upcast(),
                self.styles.clone().upcast(),
                self.quote.clone().upcast(),
                self.alignment.clone().upcast(),
                self.line_spacing.clone().upcast(),
                self.direction.clone().upcast(),
            ],
            vec![
                insert.link.clone().upcast(),
                insert.emoji.clone().upcast(),
                insert.horizontal_rule.clone().upcast(),
                insert.table.clone().upcast(),
                insert.image.clone().upcast(),
            ],
        ]
    }

    /// The controls as compact runs of icons that wrap to the dialog's width.
    pub(crate) fn strip(&self) -> gtk::FlowBox {
        let strip = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .column_spacing(8)
            .row_spacing(4)
            .max_children_per_line(5)
            .hexpand(true)
            .build();
        for widgets in self.runs() {
            let run = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            run.set_halign(gtk::Align::Start);
            for widget in widgets {
                run.append(&widget);
            }
            let child = gtk::FlowBoxChild::builder().child(&run).focusable(false).build();
            strip.append(&child);
        }
        strip
    }

    /// Enable or disable every control (they only act on the rich editor).
    pub(crate) fn set_sensitive(&self, sensitive: bool) {
        self.shared.rich.set(sensitive);
        for widget in self.runs().into_iter().flatten() {
            widget.set_sensitive(sensitive);
        }
        if !sensitive {
            self.show(&FormatState::default());
        }
    }

    /// Draws `state` on the controls, without applying anything.
    fn show(&self, state: &FormatState) {
        self.shared.syncing.set(true);
        self.shared.painting.set(state.painting);
        for (button, active) in [
            (&self.painter, state.painting),
            (&self.bold, state.bold),
            (&self.italic, state.italic),
            (&self.underline, state.underline),
            (&self.strikethrough, state.strikethrough),
            (&self.superscript, state.superscript),
            (&self.subscript, state.subscript),
            (&self.bullets, state.bullets),
            (&self.numbering, state.numbering),
            (&self.quote, state.quote),
        ] {
            button.set_active(active);
        }
        let rich = self.shared.rich.get();
        self.undo.set_sensitive(rich && state.can_undo);
        self.redo.set_sensitive(rich && state.can_redo);
        self.font_family.show(&font_label(&state.font_family));
        self.font_size.show(&size_label(state.size_pt));
        for (name, value) in [
            ("style", state.block.clone()),
            ("align", state.align.clone()),
            ("spacing", spacing_target(state.line_height)),
            ("direction", state.direction.clone()),
        ] {
            if let Some(action) = self.actions.lookup_action(name).and_downcast::<gio::SimpleAction>() {
                action.set_state(&value.to_variant());
            }
        }
        match &*self.shared.alignment_icon.borrow() {
            Some(icon) => icon.set_icon_name(alignment_icon(&state.align)),
            None => self.alignment.set_icon_name(alignment_icon(&state.align)),
        }
        self.shared.syncing.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::{build_rich_editor, read_content};

    #[test]
    fn a_reported_state_is_parsed() {
        let state = parse_state(r#"{"bold":true,"align":"center","block":"h2","lineHeight":1.5,"fontFamily":"Arial","sizePt":10.5,"color":"rgb(0, 0, 0)","highlight":null}"#)
            .expect("valid");
        assert!(state.bold && !state.italic);
        assert_eq!(
            (state.align.as_str(), state.block.as_str(), state.line_height, state.size_pt),
            ("center", "h2", Some(1.5), 10.5)
        );
        assert_eq!(parse_state(r#"{"lineHeight":null}"#), Some(FormatState::default()));
        assert_eq!(parse_state("not json"), None);
    }

    #[test]
    fn font_stacks_name_the_font_and_a_fallback() {
        assert_eq!(font_stack("Serif", false), "serif");
        assert_eq!(font_stack("Calibri", false), "\"Calibri\", sans-serif");
        assert_eq!(font_stack("Fira Code", true), "\"Fira Code\", monospace");
        assert_eq!(font_stack("a\"; color: red", false), "\"a color: red\", sans-serif");
        assert_eq!(font_label("\"Fira Code\", monospace"), "Fira Code");
        assert_eq!(font_label("system-ui, sans-serif"), "Sans-serif");
        assert_eq!(font_label("monospace"), "Monospace");
    }

    #[test]
    fn sizes_and_spacings_match_their_entries() {
        assert_eq!(size_label(12.0), "12");
        assert_eq!(size_label(10.5), "10.5");
        assert_eq!(size_label(14.04), "14");
        assert_eq!(spacing_target(None), "1");
        assert_eq!(spacing_target(Some(1.15)), "1.15");
        assert_eq!(spacing_target(Some(1.3)), "", "an odd spacing ticks no entry");
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn block_on<T: 'static>(future: impl std::future::Future<Output = T> + 'static) -> T {
        let slot = Rc::new(RefCell::new(None));
        let result = slot.clone();
        glib::spawn_future_local(async move {
            let value = future.await;
            result.replace(Some(value));
        });
        wait_for("a future", || slot.borrow().is_some());
        let value = slot.borrow_mut().take();
        value.expect("just set")
    }

    /// Runs `script` in the page script's world.
    fn js(view: &Rc<webkit::WebView>, script: &str) -> String {
        let (view, script) = (view.clone(), script.to_string());
        block_on(async move {
            view.evaluate_javascript_future(&script, Some(SCRIPT_WORLD), None)
                .await
                .expect("script runs")
                .to_str()
                .to_string()
        })
    }

    fn html(view: &Rc<webkit::WebView>) -> String {
        let view = view.clone();
        block_on(async move { read_content(&view).await.expect("readable").html })
    }

    fn select(view: &Rc<webkit::WebView>, selector: &str) {
        js(
            view,
            &format!(
                "var r = document.createRange(); r.selectNodeContents(document.querySelector('{selector}')); getSelection().removeAllRanges(); getSelection().addRange(r); ''"
            ),
        );
    }

    struct Editor {
        window: gtk::Window,
        view: Rc<webkit::WebView>,
        controls: FormatControls,
    }

    fn editor(body: &str) -> Editor {
        let (view, controls) = build_rich_editor(body.to_string());
        let loaded = Rc::new(Cell::new(false));
        {
            let loaded = loaded.clone();
            view.connect_load_changed(move |_, event| loaded.set(loaded.get() || event == webkit::LoadEvent::Finished));
        }
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&controls.strip());
        content.append(&*view);
        let window = gtk::Window::builder().default_width(720).default_height(400).child(&content).build();
        window.present();
        wait_for("the page", || loaded.get());
        Editor { window, view, controls }
    }

    /// Closes the editor as its dialog does, and checks that all of it goes.
    fn close(editor: Editor) {
        let Editor { window, view, controls } = editor;
        let watched = [
            ("view", crate::gtk_test::weak(&*view)),
            ("bold", crate::gtk_test::weak(&controls.bold)),
            ("paste", crate::gtk_test::weak(&controls.paste)),
            ("highlight", crate::gtk_test::weak(&controls.highlight)),
            ("font", crate::gtk_test::weak(controls.font_family())),
        ];
        gtk::prelude::GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
        window.set_child(None::<&gtk::Widget>);
        window.destroy();
        drop((controls, view, window));
        crate::gtk_test::assert_freed(&watched);
    }

    /// The whole of an editor's life in one test: GTK tests skip themselves
    /// when another test's thread has GTK, so one that runs should cover much.
    #[test]
    fn toolbar_formats_the_text_and_follows_the_cursor() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let Editor { window, view, controls } = editor(r#"<p id="a">Hello big world</p><p id="b">second line</p><p id="c"><font face="Arial" size="5" color="red">old</font></p>"#);

        // `<font>` becomes a styled span in what is sent, family included, and
        // reading leaves the page alone.
        let page = js(&view, "document.body.innerHTML");
        let sent = html(&view);
        assert!(
            sent.contains("font-family: Arial") && sent.contains("font-size: 18pt") && sent.contains("color: red"),
            "{sent}"
        );
        assert!(!sent.contains("<font"), "{sent}");
        assert_eq!(js(&view, "document.body.innerHTML"), page);

        // The controls follow the cursor.
        select(&view, "#c font");
        wait_for("the size box", || controls.font_size.selected().as_deref() == Some("18"));
        assert_eq!(controls.font_family.selected().as_deref(), Some("Arial"));
        assert_eq!(html(&view), sent, "showing a state applies nothing");

        // Bold: the button, the text and the button's own state.
        select(&view, "#a");
        wait_for("the size box", || controls.font_size.selected().as_deref() == Some("12"));
        controls.bold.emit_clicked();
        wait_for("bold text", || html(&view).contains("<b>Hello big world</b>"));
        wait_for("a lit Bold", || controls.bold.is_active());
        wait_for("Undo", || controls.undo.is_sensitive());
        controls.undo.emit_clicked();
        wait_for("bold undone", || !html(&view).contains("<b>"));
        wait_for("an unlit Bold", || !controls.bold.is_active());

        // Font and size, from the boxes.
        controls.font_size.dropdown.set_selected(controls.font_size.position("10.5").expect("a listed size"));
        wait_for("the size", || html(&view).contains("font-size: 10.5pt"));
        controls
            .font_family
            .dropdown
            .set_selected(controls.font_family.position("Monospace").expect("a listed font"));
        wait_for("the font", || html(&view).contains("font-family: monospace"));

        // The menus' actions, each undone in one step.
        let activate = |name: &str, target: &str| controls.actions.activate_action(name, Some(&target.to_variant()));
        let plain = html(&view);
        for (name, target, expected) in [
            ("case", "upper", "HELLO BIG WORLD"),
            ("spacing", "1.5", "line-height: 1.5"),
            ("direction", "rtl", "dir=\"rtl\""),
            ("align", "center", "text-align: center"),
            ("style", "h1", "<h1"),
        ] {
            select(&view, "p");
            activate(name, target);
            wait_for(expected, || html(&view).contains(expected));
            assert!(!html(&view).contains("--lookout"), "no marker is sent");
            view.execute_editing_command("Undo");
            wait_for(&format!("{name} undone"), || html(&view) == plain);
            view.execute_editing_command("Redo");
            wait_for(&format!("{name} redone"), || html(&view).contains(expected));
            view.execute_editing_command("Undo");
            wait_for(&format!("{name} undone again"), || html(&view) == plain);
        }

        // A size chosen with nothing selected holds for what is typed next,
        // Enter included, and is gone once the cursor is moved.
        js(&view, "getSelection().collapse(document.querySelector('#b').firstChild, 6); lookoutEditor.fontSize(20); ''");
        view.execute_editing_command("InsertNewline");
        js(&view, "''");
        js(&view, "document.execCommand('insertText', false, 'typed'); ''");
        wait_for("the typed text", || html(&view).contains("typed"));
        assert!(html(&view).contains("font-size: 20pt") && !html(&view).contains("36pt"), "{}", html(&view));
        // One step: WebKit counts Enter and the typing after it as one.
        view.execute_editing_command("Undo");
        wait_for("the typing undone", || html(&view) == plain);

        // The format painter carries the look over, once.
        select(&view, "#c font");
        controls.painter.emit_clicked();
        wait_for("the painter", || controls.shared.painting.get() && controls.painter.is_active());
        select(&view, "#b");
        js(&view, "lookoutEditor.applyPainter(); ''");
        wait_for("the painted text", || {
            let html = html(&view);
            html.split("id=\"b\"").nth(1).is_some_and(|rest| {
                let rest = rest.split("id=\"c\"").next().unwrap_or_default();
                rest.contains("18pt") && rest.contains("Arial") && rest.contains("rgb(255, 0, 0)")
            })
        });
        wait_for("the painter to let go", || !controls.painter.is_active());

        // The plain-text editor turns everything off and unlit.
        controls.set_sensitive(false);
        assert!(!controls.bold.is_sensitive() && !controls.undo.is_sensitive());

        close(Editor { window, view, controls });
    }

    #[test]
    fn pastes_are_cleaned_in_every_mode() {
        if !crate::gtk_test::gtk_ready() {
            return;
        }
        let Editor { window, view, controls } = editor("<p>x</p>");
        const SOURCE: &str = r#"<style>.k { color: green; mso-x: 1; background: url(http://t/b) }</style><p class="k" onclick="x()" style="font-family: Arial">Hi <b>bold</b><script>1</script><img src="http://t/x.png" alt="logo"> <a href="https://t/">link</a></p>"#;
        let clipboard = view.clipboard();
        let copy = || {
            let provider = gtk::gdk::ContentProvider::new_union(&[
                gtk::gdk::ContentProvider::for_bytes("text/html", &glib::Bytes::from_static(SOURCE.as_bytes())),
                gtk::gdk::ContentProvider::for_bytes("text/plain;charset=utf-8", &glib::Bytes::from_static(b"Hi bold")),
            ]);
            clipboard.set_content(Some(&provider)).expect("the clipboard takes it");
        };
        let mut results = Vec::new();
        for mode in ["keep", "merge", "text"] {
            copy();
            js(&view, "document.body.innerHTML = '<p>x</p>'; ''");
            select(&view, "p");
            controls.actions.activate_action("paste", Some(&mode.to_variant()));
            wait_for(mode, || html(&view).contains("Hi"));
            results.push(html(&view));
        }
        for html in &results {
            for unwanted in ["http://", "onclick", "script", "mso-", "class="] {
                assert!(!html.contains(unwanted), "{unwanted} in {html}");
            }
        }
        assert!(
            results[0].contains("Arial") && results[0].contains("green") && results[0].contains("logo"),
            "keep: {}",
            results[0]
        );
        assert!(results[1].contains("<b>bold</b>") && results[1].contains("https://t/"), "merge: {}", results[1]);
        assert!(!results[1].contains("Arial") && !results[1].contains("green"), "merge: {}", results[1]);
        assert!(!results[2].contains("<b>") && results[2].contains("Hi bold"), "text: {}", results[2]);
        close(Editor { window, view, controls });
    }
}
