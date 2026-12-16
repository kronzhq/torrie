//! Settings window. Every change is applied and saved immediately.

use std::{path::PathBuf, sync::Arc, time::Duration};

use gpui::{
    AnyElement, ClipboardItem, Context, Corner, Div, Entity, EntityId, FocusHandle, FontWeight,
    Hsla, KeyDownEvent, MouseButton, PathPromptOptions, Rgba, ScrollHandle, SharedString, Stateful,
    Subscription, Window, anchored, deferred, div, point, prelude::*, px, relative,
};
use serde_json::Value;

use crate::{
    engine::{Appearance, Engine, Settings},
    field::{Edited, TextField},
    plugins::{self, Kind, Plugin, Setting},
    rss::Feed,
    theme::{self, *},
    window::drag_region,
};

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Port,
    Peers,
    Down,
    Up,
    Ratio,
    AltDown,
    AltUp,
    AltBegin,
    AltEnd,
    RpcPort,
    BlocklistUrl,
    QueueSize,
    SeedTime,
}

impl Field {
    const ALL: [Field; 13] = [
        Field::Port,
        Field::Peers,
        Field::Down,
        Field::Up,
        Field::Ratio,
        Field::AltDown,
        Field::AltUp,
        Field::AltBegin,
        Field::AltEnd,
        Field::RpcPort,
        Field::BlocklistUrl,
        Field::QueueSize,
        Field::SeedTime,
    ];

    fn get(self, s: &Settings) -> String {
        match self {
            Field::Port => s.peer_port.to_string(),
            Field::Peers => s.peer_limit_per_torrent.to_string(),
            Field::Down => s.speed_limit_down_kbps.to_string(),
            Field::Up => s.speed_limit_up_kbps.to_string(),
            Field::Ratio => format!("{:.2}", s.ratio_limit),
            Field::AltDown => s.alt_speed_down_kbps.to_string(),
            Field::AltUp => s.alt_speed_up_kbps.to_string(),
            Field::AltBegin => hhmm(s.alt_speed_begin),
            Field::AltEnd => hhmm(s.alt_speed_end),
            Field::RpcPort => s.rpc_port.to_string(),
            Field::BlocklistUrl => s.blocklist_url.clone(),
            Field::QueueSize => s.queue_size.to_string(),
            Field::SeedTime => s.seed_time_limit.to_string(),
        }
    }

    /// Parses typed input (`Settings::sanitize` clamps it); `None` leaves the setting unchanged.
    fn set(self, s: &mut Settings, text: &str) -> Option<()> {
        let kbps = || text.parse::<u32>().ok();
        match self {
            Field::Port => s.peer_port = text.parse::<u16>().ok().filter(|&p| p > 0)?,
            Field::Peers => s.peer_limit_per_torrent = text.parse::<usize>().ok()?,
            Field::Down => s.speed_limit_down_kbps = kbps()?,
            Field::Up => s.speed_limit_up_kbps = kbps()?,
            Field::Ratio => s.ratio_limit = text.parse::<f64>().ok()?,
            Field::AltDown => s.alt_speed_down_kbps = kbps()?,
            Field::AltUp => s.alt_speed_up_kbps = kbps()?,
            Field::AltBegin => s.alt_speed_begin = parse_time(text)?,
            Field::AltEnd => s.alt_speed_end = parse_time(text)?,
            Field::RpcPort => s.rpc_port = text.parse::<u16>().ok().filter(|&p| p > 0)?,
            Field::QueueSize => s.queue_size = text.parse::<usize>().ok()?,
            Field::SeedTime => s.seed_time_limit = text.parse::<u32>().ok()?,
            Field::BlocklistUrl => {
                s.blocklist_url = Some(text.trim()).filter(|t| !t.is_empty())?.into()
            }
        }
        Some(())
    }
}

const TABS: [&str; 6] = [
    "General",
    "Appearance",
    "Bandwidth",
    "Network",
    "RSS",
    "Plugins",
];
const RSS_TAB: usize = 4;
pub const PLUGINS_TAB: usize = 5;

/// What a text field edits: one of Torrie's settings, or a plugin's (plugin id, setting key).
#[derive(Clone, PartialEq)]
enum Target {
    Builtin(Field),
    Plugin(String, String),
    /// Index zero edits the URL. Each subsequent field edits one rule.
    FeedField(usize),
}

fn hhmm(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// gpui's name for the platform UI font (SF Pro on macOS).
const SYSTEM_FONT: &str = ".SystemUIFont";

const PICKER_WIDTH: f32 = 216.;
const PICKER_HEIGHT: f32 = 28.;

const APPEARANCE_MODES: [(Appearance, &str); 3] = [
    (Appearance::System, "System"),
    (Appearance::Light, "Light"),
    (Appearance::Dark, "Dark"),
];

fn appearance_ix(a: Appearance) -> usize {
    match a {
        Appearance::System => 0,
        Appearance::Light => 1,
        Appearance::Dark => 2,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picker {
    LightTheme,
    DarkTheme,
    Font,
}

impl Picker {
    fn ix(self) -> usize {
        match self {
            Picker::LightTheme => 0,
            Picker::DarkTheme => 1,
            Picker::Font => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FontChoice {
    ThemeDefault,
    System,
    Family(SharedString),
}

impl FontChoice {
    fn to_setting(&self) -> Option<String> {
        match self {
            FontChoice::ThemeDefault => None,
            FontChoice::System => Some(SYSTEM_FONT.into()),
            FontChoice::Family(f) => Some(f.to_string()),
        }
    }

    fn is_selected(&self, saved: Option<&str>) -> bool {
        match self {
            FontChoice::ThemeDefault => saved.is_none(),
            FontChoice::System => saved == Some(SYSTEM_FONT),
            FontChoice::Family(f) => saved == Some(f.as_ref()),
        }
    }
}

fn filter_fonts(query: &str, theme_font: &str, installed: &[SharedString]) -> Vec<FontChoice> {
    let q = query.trim().to_lowercase();
    let matches = |text: &str| q.is_empty() || text.to_lowercase().contains(&q);
    let mut out = Vec::new();
    if matches("theme default") || matches(font_label(theme_font)) {
        out.push(FontChoice::ThemeDefault);
    }
    if matches(font_label(SYSTEM_FONT)) || matches("system") {
        out.push(FontChoice::System);
    }
    for f in installed {
        if matches(f.as_ref()) {
            out.push(FontChoice::Family(f.clone()));
        }
    }
    out
}

fn step_highlight(current: usize, len: usize, key: &str) -> usize {
    if len == 0 {
        return 0;
    }
    let last = len - 1;
    let current = current.min(last);
    match key {
        "down" => (current + 1).min(last),
        "up" => current.saturating_sub(1),
        "home" => 0,
        "end" => last,
        _ => current,
    }
}

fn step_accent(current: Option<&str>, delta: isize) -> Option<String> {
    let pos: usize = match current {
        None => 0,
        Some(hex) => ACCENTS
            .iter()
            .position(|a| a.eq_ignore_ascii_case(hex))
            .map_or(0, |i| i + 1),
    };
    let next = (pos as isize + delta).clamp(0, ACCENTS.len() as isize) as usize;
    if next == 0 {
        None
    } else {
        Some(ACCENTS[next - 1].into())
    }
}

fn font_label(family: &str) -> &str {
    if family == SYSTEM_FONT {
        "System (SF Pro)"
    } else {
        family
    }
}

/// Minutes after midnight from `9`, `9:30`, `0930` or `21:05`.
fn parse_time(text: &str) -> Option<u16> {
    let (h, m) = match text.split_once(':') {
        Some((h, m)) => (h.parse::<u16>().ok()?, m.parse::<u16>().ok()?),
        None if text.len() <= 2 => (text.parse().ok()?, 0),
        None => {
            let n: u16 = text.parse().ok()?;
            (n / 100, n % 100)
        }
    };
    (h < 24 && m < 60).then_some(h * 60 + m)
}

pub struct Preferences {
    engine: Arc<Engine>,
    settings: Settings,
    /// One per `Field::ALL`; each commits when it loses focus.
    fields: Vec<Entity<TextField>>,
    /// Plugins' text settings, made as they're first shown; each commits when it loses focus.
    plugin_fields: Vec<(Target, Entity<TextField>)>,
    /// Empty while browsing subscriptions.
    feed: Vec<Entity<TextField>>,
    editing: Option<Feed>,
    feed_error: Option<String>,
    /// The field typed into, as of this render (for its outline).
    focused: Option<EntityId>,
    /// Read when the window opens and on Reload.
    plugins: Vec<(String, Result<Plugin, String>)>,
    /// Index into `TABS`.
    tab: usize,
    /// The selected tab's sliding fill, by index.
    tab_pill: Tween,
    /// The selected appearance mode's sliding fill, by index.
    appearance_pill: Tween,
    /// Focus handles for keyboard navigation in the Appearance pane.
    appearance_focus: FocusHandle,
    accent_focus: FocusHandle,
    /// Currently open Appearance dropdown; at most one at a time.
    open_picker: Option<Picker>,
    /// Keyboard/hover highlighted option in the open picker.
    picker_highlight: usize,
    /// Scroll state of the open picker's list.
    picker_scroll: ScrollHandle,
    /// Deferred initial scroll once the newly opened picker list has measured its bounds.
    picker_scroll_pending: Option<usize>,
    /// Focus handle for theme picker dropdowns while open.
    picker_focus: FocusHandle,
    /// Focus handles for the Light theme, Dark theme and Font trigger buttons.
    trigger_focus: [FocusHandle; 3],
    /// Search input inside the Font dropdown.
    font_search: Entity<TextField>,
    /// Installed font families, loaded when the Font picker opens.
    fonts: Option<Vec<SharedString>>,
    /// Whether Torrie opens magnet links and .torrent files (None when unbundled); read on open and on change.
    default_app: Option<bool>,
    _subs: Vec<Subscription>,
}

impl Preferences {
    pub fn new(
        engine: Arc<Engine>,
        tab: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::macos::sync_login_item(&engine);
        // Picks up changes made in System Settings.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let sync = |this: &mut Self, cx: &mut Context<Self>| {
                    crate::macos::sync_login_item(&this.engine);
                    if this.tab == RSS_TAB
                        && this.feed.is_empty()
                        && !this.settings.rss_feeds.is_empty()
                    {
                        cx.notify();
                    }
                    let current = this.engine.settings();
                    if this.settings != current {
                        for (input, field) in this.fields.iter().zip(Field::ALL) {
                            let previous = field.get(&this.settings);
                            let value = field.get(&current);
                            if value != previous
                                && input.read(cx).text() == previous
                                && this.focused != Some(input.entity_id())
                            {
                                input.update(cx, |f, cx| f.set_text(value, cx));
                            }
                        }
                        this.settings = current;
                        cx.notify();
                    }
                    let want_motion = this.settings.animations && !theme::system_reduces_motion();
                    if want_motion != theme::motion(cx) {
                        theme::apply(&this.settings, cx);
                        cx.notify();
                    }
                };
                if this.update(cx, sync).is_err() {
                    break;
                }
            }
        })
        .detach();
        let settings = engine.settings();
        let fields: Vec<_> = (Field::ALL.iter())
            .map(|&field| {
                cx.new(|cx| {
                    let f = TextField::new(field.get(&settings), "", cx);
                    if field == Field::BlocklistUrl {
                        return f.only(|_| true, 2000);
                    }
                    let f = f.right();
                    match field {
                        Field::Ratio => f.only(|c| c.is_ascii_digit() || c == '.', 9),
                        Field::AltBegin | Field::AltEnd => {
                            f.only(|c| c.is_ascii_digit() || c == ':', 5)
                        }
                        _ => f.digits(9),
                    }
                })
            })
            .collect();
        let mut _subs: Vec<Subscription> = (fields.iter().zip(Field::ALL))
            .map(|(f, field)| {
                let h = f.read(cx).focus_handle().clone();
                cx.on_blur(&h, window, move |this, _, cx| {
                    this.commit(&Target::Builtin(field), cx)
                })
            })
            .collect();
        let font_search = cx.new(|cx| TextField::new("", "Search fonts…", cx).only(|_| true, 120));
        _subs.push(cx.subscribe(&font_search, |this, _, _: &Edited, cx| {
            this.picker_highlight = 0;
            this.picker_scroll.scroll_to_item(0);
            cx.notify();
        }));
        // Pick up theme files edited since launch.
        theme::apply(&settings, cx);
        let appearance_pill = Tween::new(appearance_ix(settings.appearance) as f32);
        Self {
            settings,
            engine,
            fields,
            plugin_fields: vec![],
            feed: vec![],
            editing: None,
            feed_error: None,
            focused: None,
            plugins: plugins::list(),
            tab,
            tab_pill: Tween::new(tab as f32),
            appearance_pill,
            appearance_focus: cx.focus_handle(),
            accent_focus: cx.focus_handle(),
            open_picker: None,
            picker_highlight: 0,
            picker_scroll: ScrollHandle::new(),
            picker_scroll_pending: None,
            picker_focus: cx.focus_handle(),
            trigger_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            font_search,
            fonts: None,
            default_app: crate::macos::is_default_app(),
            _subs,
        }
    }

    pub fn show_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.open_picker = None;
        self.picker_scroll_pending = None;
        self.tab = tab;
        self.plugins = plugins::list();
        self.default_app = crate::macos::is_default_app();
        cx.notify();
    }

    fn update(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        self.engine.update_settings(f);
        self.settings = self.engine.settings();
        theme::apply(&self.settings, cx);
        crate::macos::apply(&self.settings, cx);
        cx.notify();
    }

    fn text_field(&self, target: &Target) -> Option<&Entity<TextField>> {
        match target {
            Target::Builtin(field) => Some(&self.fields[*field as usize]),
            Target::FeedField(i) => self.feed.get(*i),
            _ => (self.plugin_fields.iter()).find_map(|(t, f)| (t == target).then_some(f)),
        }
    }

    /// What a field stands for: the setting as saved.
    fn value(&self, target: &Target) -> String {
        match target {
            Target::Builtin(field) => field.get(&self.settings),
            Target::Plugin(id, key) => (self.plugins.iter())
                .filter_map(|(_, p)| p.as_ref().ok())
                .filter(|p| p.id == *id)
                .flat_map(|p| p.manifest.contributes.settings.iter())
                .find(|s| s.key == *key)
                .map(|s| plugins::text(&plugins::value(id, s, &self.settings)))
                .unwrap_or_default(),
            Target::FeedField(_) => String::new(),
        }
    }

    /// Puts a field's text back to the setting as saved.
    fn show(&mut self, target: &Target, cx: &mut Context<Self>) {
        let text = self.value(target);
        if let Some(f) = self.text_field(target) {
            f.update(cx, |f, cx| f.set_text(text, cx));
        }
    }

    fn commit(&mut self, target: &Target, cx: &mut Context<Self>) {
        if matches!(target, Target::FeedField(_)) {
            return; // kept until Add
        }
        let Some(text) = self
            .text_field(target)
            .map(|f| f.read(cx).text().to_owned())
        else {
            return;
        };
        match target {
            Target::Builtin(field) => self.update(cx, |s| _ = field.set(s, &text)),
            // Untouched: committing would restart the plugin for nothing.
            Target::Plugin(id, key) if text != self.value(target) => {
                self.set_plugin(id.clone(), key.clone(), Value::String(text), cx)
            }
            _ => {}
        }
        self.show(target, cx);
        cx.notify();
    }

    /// Makes fields for plugins' text settings not shown before.
    fn add_plugin_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets: Vec<Target> = (self.plugins.iter())
            .filter_map(|(_, p)| p.as_ref().ok())
            .flat_map(|p| {
                (p.manifest.contributes.settings.iter())
                    .filter(|s| matches!(s.kind, Kind::String))
                    .map(|s| Target::Plugin(p.id.clone(), s.key.clone()))
            })
            .filter(|t| self.text_field(t).is_none())
            .collect();
        for target in targets {
            let value = self.value(&target);
            let f = cx.new(|cx| TextField::new(value, "", cx).only(|_| true, 1000));
            let h = f.read(cx).focus_handle().clone();
            let t = target.clone();
            (self._subs).push(cx.on_blur(&h, window, move |this, _, cx| this.commit(&t, cx)));
            self.plugin_fields.push((target, f));
        }
    }

    /// Saves a plugin's setting and restarts its plugin process, which reads settings when it starts.
    fn set_plugin(&mut self, id: String, key: String, v: Value, cx: &mut Context<Self>) {
        if self
            .settings
            .plugin_settings
            .get(&id)
            .and_then(|m| m.get(&key))
            == Some(&v)
        {
            return;
        }
        self.update(cx, |s| {
            _ = s
                .plugin_settings
                .entry(id.clone())
                .or_default()
                .insert(key, v)
        });
        plugins::restart(&self.engine, &id);
    }

    /// Enter and Tab end the edit (blurring commits it); Esc puts the field back first.
    fn key(
        &mut self,
        target: &Target,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ev.keystroke.key.as_str() {
            "enter" if matches!(target, Target::FeedField(_)) => self.save_feed(cx),
            "enter" | "tab" => {}
            "escape" => self.show(target, cx),
            _ => return,
        }
        window.blur();
        cx.stop_propagation();
    }

    fn field(
        &self,
        field: Field,
        suffix: &'static str,
        enabled: bool,
        t: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        self.input(Target::Builtin(field), suffix, enabled, t, cx)
    }

    fn input(
        &self,
        target: Target,
        suffix: &'static str,
        enabled: bool,
        t: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(input) = self.text_field(&target) else {
            return div().into_any_element();
        };
        let focused = self.focused == Some(input.entity_id());
        // Plugins' text settings are wider.
        let w = match (&target, suffix.is_empty()) {
            (
                Target::Plugin(..) | Target::Builtin(Field::BlocklistUrl) | Target::FeedField(_),
                _,
            ) => 200.,
            (_, true) => 92.,
            (_, false) => 120.,
        };
        div()
            .on_key_down(cx.listener(move |this, ev, window, cx| this.key(&target, ev, window, cx)))
            .h(px(28.))
            .w(px(w))
            .flex_none()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .rounded(t.r_md())
            .bg(t.elevated)
            .border_1()
            .border_color(if focused { t.accent } else { t.border })
            .when(!enabled, |d| d.opacity(DISABLED))
            .child(div().flex_1().min_w_0().h_full().child(input.clone()))
            .when(!suffix.is_empty(), |d| {
                d.child(div().flex_none().text_color(t.muted).child(suffix))
            })
            .into_any_element()
    }

    fn switch(
        &self,
        id: &'static str,
        on: bool,
        t: &Theme,
        cx: &Context<Self>,
        f: fn(&mut Settings, bool),
    ) -> AnyElement {
        toggle(id, on, t)
            .on_click(cx.listener(move |this, _, _, cx| this.update(cx, |s| f(s, !on))))
            .into_any_element()
    }

    /// Whether Torrie opens magnet links and .torrent files, with a button to make it; None when unbundled.
    fn default_app_row(&self, t: &Theme, cx: &Context<Self>) -> Option<Div> {
        let on = self.default_app?;
        let detail = if on {
            "Torrie opens magnet links and .torrent files"
        } else {
            "Another app opens magnet links and .torrent files"
        };
        let make = button("default-app", "Make Default", t, false).on_click(cx.listener(
            |this, _, _, cx| {
                if let Err(e) = crate::macos::make_default_app() {
                    let e = format!("Couldn't make Torrie the default torrent app (error {e})");
                    this.engine.report(e);
                }
                this.default_app = crate::macos::is_default_app();
                cx.notify();
            },
        ));
        Some(row("Default torrent app", detail, t).when(!on, |r| r.child(make)))
    }

    fn base_theme<'a>(&self, dark: bool, themes: &'a Themes) -> Option<&'a Theme> {
        let chosen = if dark {
            &self.settings.dark_theme
        } else {
            &self.settings.light_theme
        };
        themes.resolve(chosen, dark).map(|r| r.theme)
    }

    fn base_theme_font(&self, t: &Theme, cx: &gpui::App) -> SharedString {
        let themes = cx.global::<Themes>();
        self.base_theme(t.dark, themes)
            .map(|th| th.font.clone())
            .unwrap_or_else(|| t.font.clone())
    }

    fn open_picker(&mut self, picker: Picker, window: &mut Window, cx: &mut Context<Self>) {
        if self.open_picker == Some(picker) {
            self.close_picker(true, window, cx);
            return;
        }
        self.open_picker = Some(picker);
        self.picker_scroll = ScrollHandle::new();
        match picker {
            Picker::LightTheme | Picker::DarkTheme => {
                let dark = picker == Picker::DarkTheme;
                let chosen = if dark {
                    &self.settings.dark_theme
                } else {
                    &self.settings.light_theme
                };
                let themes = cx.global::<Themes>();
                let resolved_name = themes.resolve(chosen, dark).map(|r| r.name);
                self.picker_highlight = themes
                    .list
                    .iter()
                    .filter(|(_, th)| th.dark == dark)
                    .position(|(n, _)| Some(n.as_str()) == resolved_name || n == chosen)
                    .unwrap_or(0);
                self.picker_scroll_pending = Some(self.picker_highlight);
                self.picker_focus.focus(window);
            }
            Picker::Font => {
                let mut fonts: Vec<SharedString> = cx
                    .text_system()
                    .all_font_names()
                    .into_iter()
                    // Dot-prefixed families are macOS internals.
                    .filter(|f| !f.starts_with('.'))
                    .map(Into::into)
                    .collect();
                fonts.sort_by_key(|a| a.to_lowercase());
                fonts.dedup();
                self.font_search.update(cx, |f, cx| f.set_text("", cx));
                let t = Theme::of(window, cx);
                let base_font = self.base_theme_font(&t, cx);
                let choices = filter_fonts("", &base_font, &fonts);
                self.picker_highlight = choices
                    .iter()
                    .position(|c| c.is_selected(self.settings.font.as_deref()))
                    .unwrap_or(0);
                self.fonts = Some(fonts);
                self.picker_scroll_pending = Some(self.picker_highlight);
                self.font_search.read(cx).focus_handle().focus(window);
            }
        }
        cx.notify();
    }

    fn close_picker(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_scroll_pending = None;
        let Some(prev) = self.open_picker.take() else {
            return;
        };
        if prev == Picker::Font {
            self.font_search.update(cx, |f, cx| f.set_text("", cx));
        }
        if restore_focus {
            self.trigger_focus[prev.ix()].focus(window);
        } else if prev == Picker::Font || self.picker_focus.is_focused(window) {
            window.blur();
        }
        cx.notify();
    }

    /// Keyboard navigation and Escape dismissal for whichever Appearance picker is open.
    fn picker_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.open_picker else {
            return;
        };
        let key = ev.keystroke.key.as_str();
        match key {
            "escape" => {
                self.close_picker(true, window, cx);
                cx.stop_propagation();
                return;
            }
            "tab" => {
                self.close_picker(false, window, cx);
                return;
            }
            _ => {}
        }
        let is_font = picker == Picker::Font;
        let is_confirm = key == "enter" || (!is_font && key == "space");
        let is_nav = matches!(key, "up" | "down") || (!is_font && matches!(key, "home" | "end"));
        if !is_confirm && !is_nav {
            return;
        }

        match picker {
            Picker::LightTheme | Picker::DarkTheme => {
                let dark = picker == Picker::DarkTheme;
                let names: Vec<String> = cx
                    .global::<Themes>()
                    .list
                    .iter()
                    .filter(|(_, th)| th.dark == dark)
                    .map(|(n, _)| n.clone())
                    .collect();
                if names.is_empty() {
                    return;
                }
                if is_confirm {
                    let ix = self.picker_highlight.min(names.len() - 1);
                    let name = names[ix].clone();
                    self.update(cx, |s| match dark {
                        true => s.dark_theme = name,
                        false => s.light_theme = name,
                    });
                    self.close_picker(true, window, cx);
                } else {
                    self.picker_highlight = step_highlight(self.picker_highlight, names.len(), key);
                    self.picker_scroll.scroll_to_item(self.picker_highlight);
                    cx.notify();
                }
            }
            Picker::Font => {
                let t = Theme::of(window, cx);
                let base_font = self.base_theme_font(&t, cx);
                let query = self.font_search.read(cx).text().to_owned();
                let installed = self.fonts.as_deref().unwrap_or(&[]);
                let choices = filter_fonts(&query, &base_font, installed);
                if choices.is_empty() {
                    if is_confirm {
                        cx.stop_propagation();
                    }
                    return;
                }
                if is_confirm {
                    let ix = self.picker_highlight.min(choices.len() - 1);
                    let font = choices[ix].to_setting();
                    self.update(cx, |s| s.font = font);
                    self.close_picker(true, window, cx);
                } else {
                    self.picker_highlight =
                        step_highlight(self.picker_highlight, choices.len(), key);
                    self.picker_scroll.scroll_to_item(self.picker_highlight);
                    cx.notify();
                }
            }
        }
        cx.stop_propagation();
    }

    /// Reusable dropdown trigger + anchored popup; only one [`Picker`] may be open at a time.
    #[allow(clippy::too_many_arguments)]
    fn picker_control(
        &self,
        picker: Picker,
        id: &'static str,
        tooltip: impl Into<SharedString>,
        content: Div,
        menu: Option<Stateful<Div>>,
        t: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let open = self.open_picker == Some(picker);
        let focus = &self.trigger_focus[picker.ix()];
        let focused = focus.is_focused(window);
        let tooltip = tooltip.into();
        div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id(id)
                    .track_focus(focus)
                    .w(px(PICKER_WIDTH))
                    .h(px(PICKER_HEIGHT))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(t.r_md())
                    .bg(t.elevated)
                    .border_1()
                    .border_color(if open || focused {
                        t.accent
                    } else {
                        t.border_strong
                    })
                    .shadow(t.lift())
                    .cursor_pointer()
                    .hover(|s| s.bg(t.hover))
                    .when(!open, |d| d.tooltip(tip(tooltip)))
                    .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space" | "down" | "up") {
                            this.open_picker(picker, window, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_picker(picker, window, cx);
                    }))
                    .child(content.flex_1().min_w_0())
                    .child(icon("caret-down", px(11.), t.muted)),
            )
            .when_some(menu, |d, menu| {
                // Anchor 4px above the trigger and offset below it so SwitchAnchor flips cleanly above when near the bottom edge.
                d.child(
                    div().absolute().right_0().top(px(-4.)).child(
                        deferred(
                            anchored()
                                .anchor(Corner::TopRight)
                                .offset(point(px(0.), px(PICKER_HEIGHT + 8.)))
                                .child(menu),
                        )
                        .with_priority(2),
                    ),
                )
            })
    }

    fn theme_picker(
        &self,
        dark: bool,
        themes: &Themes,
        t: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let picker = if dark {
            Picker::DarkTheme
        } else {
            Picker::LightTheme
        };
        let open = self.open_picker == Some(picker);
        let chosen = if dark {
            &self.settings.dark_theme
        } else {
            &self.settings.light_theme
        };
        let resolved = themes.resolve(chosen, dark);
        let display_name = resolved.as_ref().map_or(chosen.as_str(), |r| r.name);

        let trigger_content = div()
            .flex()
            .items_center()
            .gap_2()
            .when_some(resolved.as_ref(), |d, r| {
                d.child(
                    div()
                        .w(px(28.))
                        .h(px(18.))
                        .flex_none()
                        .rounded(px(3.))
                        .border_1()
                        .border_color(t.border_strong)
                        .overflow_hidden()
                        .child(preview(r.theme, true).size_full()),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(display_name.to_owned()),
            );

        let menu = open.then(|| {
            let items: Vec<&(String, Theme)> = themes
                .list
                .iter()
                .filter(|(_, th)| th.dark == dark)
                .collect();
            let highlight = self.picker_highlight.min(items.len().saturating_sub(1));
            let menu_id = if dark {
                "dark-theme-menu"
            } else {
                "light-theme-menu"
            };
            let list_id = if dark {
                "dark-theme-list"
            } else {
                "light-theme-list"
            };
            div()
                .id(menu_id)
                .track_focus(&self.picker_focus)
                .occlude()
                .w(px(244.))
                .rounded(t.r_lg())
                .bg(t.surface)
                .border_1()
                .border_color(t.border_strong)
                .shadow_lg()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(list_id)
                        .max_h(px(264.))
                        .p_1()
                        .overflow_y_scroll()
                        .track_scroll(&self.picker_scroll)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(items.into_iter().enumerate().map(|(i, (name, th))| {
                            let selected = *chosen == *name;
                            let active = i == highlight;
                            let name_click = name.clone();
                            div()
                                .id((list_id, i))
                                .h(px(38.))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_2p5()
                                .rounded(t.r_sm())
                                .cursor_pointer()
                                .when(active, |d| d.bg(t.hover))
                                .on_hover(cx.listener(move |this, hovered, _, cx| {
                                    if *hovered && this.picker_highlight != i {
                                        this.picker_highlight = i;
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let name = name_click.clone();
                                    this.update(cx, |s| match dark {
                                        true => s.dark_theme = name,
                                        false => s.light_theme = name,
                                    });
                                    this.close_picker(false, window, cx);
                                }))
                                .child(
                                    div()
                                        .w(px(46.))
                                        .h(px(28.))
                                        .flex_none()
                                        .rounded(t.r_sm())
                                        .border_1()
                                        .border_color(if selected {
                                            t.accent
                                        } else {
                                            t.border_strong
                                        })
                                        .overflow_hidden()
                                        .child(preview(th, false).size_full()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                                        .child(name.clone()),
                                )
                                .child(
                                    div()
                                        .w(px(14.))
                                        .flex_none()
                                        .flex()
                                        .justify_center()
                                        .when(selected, |d| {
                                            d.child(icon("check", px(12.), t.accent))
                                        }),
                                )
                        })),
                )
        });

        let trigger_id = if dark {
            "dark-theme-picker"
        } else {
            "light-theme-picker"
        };
        let label = if dark { "Dark theme" } else { "Light theme" };
        let control = self.picker_control(
            picker,
            trigger_id,
            display_name.to_owned(),
            trigger_content,
            menu,
            t,
            window,
            cx,
        );

        let fallback = resolved.filter(|r| r.fell_back).map(|r| {
            if r.wrong_mode {
                let mode = if dark { "light" } else { "dark" };
                format!("\"{chosen}\" is a {mode} theme; using {}", r.name)
            } else {
                format!("\"{chosen}\" is unavailable; using {}", r.name)
            }
        });
        let mut r = row(label, "", t);
        if let Some(note) = fallback {
            r = div().flex().items_center().gap_4().px_4().py_3().child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(div().text_size(px(13.)).child(label))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(11.5))
                            .line_height(px(15.))
                            .text_color(t.checking)
                            .child(icon("alert", px(12.), t.checking))
                            .child(div().min_w_0().truncate().child(note)),
                    ),
            );
        }
        r.child(control)
    }

    fn font_picker(
        &self,
        base_font: &SharedString,
        t: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let s = &self.settings;
        let open = self.open_picker == Some(Picker::Font);
        let trigger_label: SharedString = s.font.as_deref().map_or_else(
            || "Theme default".into(),
            |f| font_label(f).to_owned().into(),
        );
        let trigger_tip: SharedString = s.font.as_deref().map_or_else(
            || format!("Theme default ({})", font_label(base_font)).into(),
            |f| font_label(f).to_owned().into(),
        );
        let trigger_content = div().flex().items_center().child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .when_some(s.font.clone(), |d, f| d.font_family(f))
                .child(trigger_label),
        );

        let menu = open.then(|| {
            let query = self.font_search.read(cx).text().to_owned();
            let installed = self.fonts.as_deref().unwrap_or(&[]);
            let choices = filter_fonts(&query, base_font, installed);
            let highlight = self.picker_highlight.min(choices.len().saturating_sub(1));
            let search_focused = self.focused == Some(self.font_search.entity_id());
            let list = if choices.is_empty() {
                div()
                    .id("font-picker-list")
                    .px_3()
                    .py_4()
                    .text_center()
                    .text_size(px(11.5))
                    .text_color(t.muted)
                    .child("No matching fonts")
            } else {
                div()
                    .id("font-picker-list")
                    .max_h(px(216.))
                    .p_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.picker_scroll)
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(choices.into_iter().enumerate().map(|(i, choice)| {
                        let selected = choice.is_selected(s.font.as_deref());
                        let active = i == highlight;
                        let choice_click = choice.clone();
                        let label_el = match &choice {
                            FontChoice::ThemeDefault => div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex_none()
                                        .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                                        .child("Theme default"),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(11.))
                                        .text_color(t.muted)
                                        .font_family(base_font.clone())
                                        .child(font_label(base_font).to_owned()),
                                ),
                            FontChoice::System => div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(SharedString::from(SYSTEM_FONT))
                                .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                                .child(font_label(SYSTEM_FONT)),
                            FontChoice::Family(f) => div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(f.clone())
                                .when(selected, |d| d.font_weight(FontWeight::MEDIUM))
                                .child(f.clone()),
                        };
                        div()
                            .id(("font-option", i))
                            .h(px(28.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(t.r_sm())
                            .cursor_pointer()
                            .when(active, |d| d.bg(t.hover))
                            .on_hover(cx.listener(move |this, hovered, _, cx| {
                                if *hovered && this.picker_highlight != i {
                                    this.picker_highlight = i;
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let font = choice_click.to_setting();
                                this.update(cx, |s| s.font = font);
                                this.close_picker(false, window, cx);
                            }))
                            .child(label_el)
                            .child(
                                div()
                                    .w(px(14.))
                                    .flex_none()
                                    .flex()
                                    .justify_center()
                                    .when(selected, |d| d.child(icon("check", px(12.), t.accent))),
                            )
                    }))
            };
            div()
                .id("font-picker-menu")
                .occlude()
                .w(px(260.))
                .rounded(t.r_lg())
                .bg(t.surface)
                .border_1()
                .border_color(t.border_strong)
                .shadow_lg()
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .child(
                    div().p_1p5().border_b_1().border_color(t.border).child(
                        div()
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(t.r_md())
                            .bg(t.elevated)
                            .border_1()
                            .border_color(if search_focused { t.accent } else { t.border })
                            .child(icon("search", px(12.), t.muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(self.font_search.clone()),
                            )
                            .when(!query.is_empty(), |d| {
                                d.child(
                                    div()
                                        .id("font-search-clear")
                                        .size(px(18.))
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .justify_center()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.text.opacity(0.08)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.font_search.update(cx, |f, cx| f.set_text("", cx));
                                            this.picker_highlight = 0;
                                            this.picker_scroll.scroll_to_item(0);
                                            this.font_search.read(cx).focus_handle().focus(window);
                                            cx.notify();
                                        }))
                                        .child(icon("x", px(10.), t.muted)),
                                )
                            }),
                    ),
                )
                .child(list)
        });

        row("Font", "", t).child(self.picker_control(
            Picker::Font,
            "font-picker",
            trigger_tip,
            trigger_content,
            menu,
            t,
            window,
            cx,
        ))
    }

    fn appearance(&self, t: &Theme, window: &Window, cx: &Context<Self>) -> Vec<Div> {
        let s = &self.settings;
        let themes = cx.global::<Themes>();
        let base_theme = self.base_theme(t.dark, themes);
        let base_accent = base_theme.map_or(t.accent, |th| th.accent);
        let base_font = base_theme.map_or_else(|| t.font.clone(), |th| th.font.clone());

        let mode_detail = match s.appearance {
            Appearance::System => "Follow macOS appearance",
            Appearance::Light => "Always use light appearance",
            Appearance::Dark => "Always use dark appearance",
        };
        let mode_focused = self.appearance_focus.is_focused(window);
        let appearance_row = row("Appearance", mode_detail, t).child(
            div()
                .id("appearance-mode")
                .track_focus(&self.appearance_focus)
                .w(px(PICKER_WIDTH))
                .flex_none()
                .p(px(3.))
                .rounded(t.r_lg())
                .bg(t.elevated)
                .border_1()
                .border_color(if mode_focused {
                    t.accent
                } else {
                    gpui::transparent_black()
                })
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                    let ix = appearance_ix(this.settings.appearance);
                    let next = match ev.keystroke.key.as_str() {
                        "left" => ix.saturating_sub(1),
                        "right" => (ix + 1).min(APPEARANCE_MODES.len() - 1),
                        _ => return,
                    };
                    let mode = APPEARANCE_MODES[next].0;
                    this.update(cx, |s| s.appearance = mode);
                    cx.stop_propagation();
                }))
                .child(
                    div()
                        .relative()
                        .flex()
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(relative(
                                    self.appearance_pill.value() / APPEARANCE_MODES.len() as f32,
                                ))
                                .w(relative(1.0 / APPEARANCE_MODES.len() as f32))
                                .rounded(t.r_md())
                                .bg(t.raised(t.surface))
                                .shadow(t.lift()),
                        )
                        .children(APPEARANCE_MODES.into_iter().enumerate().map(
                            |(i, (mode, label))| {
                                let on = s.appearance == mode;
                                div()
                                    .id(("appearance", i))
                                    .flex_1()
                                    .h(px(24.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(t.r_md())
                                    .text_size(px(11.5))
                                    .cursor_pointer()
                                    .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                                    .when(!on, |d| {
                                        d.text_color(t.muted).hover(|s| s.text_color(t.text))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.update(cx, |s| s.appearance = mode)
                                    }))
                            },
                        )),
                ),
        );

        let swatch = |id: &'static str, name: &'static str, color: Option<Hsla>, on: bool| {
            div()
                .id(id)
                .size(px(20.))
                .p(px(2.))
                .rounded_full()
                .border_2()
                .border_color(if on {
                    t.text
                } else {
                    gpui::transparent_black()
                })
                .cursor_pointer()
                .when(!on, |d| d.hover(|s| s.border_color(t.border_strong)))
                .tooltip(tip(name))
                .child(match color {
                    Some(c) => div().size_full().rounded_full().bg(c),
                    // Theme default: ringed dot in the active theme's own accent.
                    None => div()
                        .size_full()
                        .rounded_full()
                        .border_2()
                        .border_color(base_accent)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(5.)).rounded_full().bg(base_accent)),
                })
        };
        let custom_accent = s
            .accent
            .as_deref()
            .filter(|a| !ACCENTS.iter().any(|hex| a.eq_ignore_ascii_case(hex)));
        let accent_detail = custom_accent.map_or_else(String::new, |hex| format!("Custom ({hex})"));
        let accent_focused = self.accent_focus.is_focused(window);
        let accents_row = row("Accent color", accent_detail, t).child(
            div()
                .id("accent-swatches")
                .track_focus(&self.accent_focus)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(4.))
                .p(px(2.))
                .rounded_full()
                .border_1()
                .border_color(if accent_focused {
                    t.accent
                } else {
                    gpui::transparent_black()
                })
                .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                    let delta = match ev.keystroke.key.as_str() {
                        "left" => -1,
                        "right" => 1,
                        _ => return,
                    };
                    let next = step_accent(this.settings.accent.as_deref(), delta);
                    this.update(cx, |s| s.accent = next);
                    cx.stop_propagation();
                }))
                .child(
                    swatch("accent-theme", "Theme default", None, s.accent.is_none()).on_click(
                        cx.listener(|this, _, _, cx| this.update(cx, |s| s.accent = None)),
                    ),
                )
                .children(ACCENTS.into_iter().zip(ACCENT_NAMES).map(|(hex, name)| {
                    let color = Rgba::try_from(hex).ok().map(Hsla::from);
                    let on = s
                        .accent
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(hex));
                    swatch(hex, name, color, on).on_click(cx.listener(move |this, _, _, cx| {
                        this.update(cx, |s| s.accent = Some(hex.into()))
                    }))
                })),
        );

        let appearance_section = section(
            "APPEARANCE",
            vec![
                appearance_row,
                self.theme_picker(false, themes, t, window, cx),
                self.theme_picker(true, themes, t, window, cx),
                accents_row,
            ],
            t,
        );

        let animations_detail = if theme::system_reduces_motion() {
            "Respects macOS Reduce Motion · Currently on"
        } else {
            "Respects macOS Reduce Motion"
        };
        let interface_section = section(
            "INTERFACE",
            vec![
                self.font_picker(&base_font, t, window, cx),
                row("Animations", animations_detail, t).child(self.switch(
                    "animations",
                    s.animations,
                    t,
                    cx,
                    |s, v| s.animations = v,
                )),
            ],
            t,
        );

        let errors = themes.errors.clone();
        let custom_rows: Vec<Div> = std::iter::once(
            div()
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .child("Install and customize themes using JSON files."),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .line_height(px(15.))
                                .text_color(t.muted)
                                .child(
                                    "Set any color, \"font\", or \"radius\" on top of \"extends\".",
                                ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        .child(
                            button("themes-folder", "Show in Finder", t, false).on_click(
                                |_, _, cx| {
                                    let dir = themes_dir();
                                    let sample = dir.join("Custom.json");
                                    cx.reveal_path(if sample.exists() { &sample } else { &dir });
                                },
                            ),
                        )
                        .child(
                            button("themes-reload", "Reload", t, false).on_click(cx.listener(
                                |this, _, _, cx| {
                                    theme::apply(&this.settings, cx);
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        )
        .chain((!errors.is_empty()).then(|| {
            div()
                .px_4()
                .py_3()
                .flex()
                .items_start()
                .gap_2()
                .text_size(px(11.5))
                .line_height(px(16.))
                .text_color(t.error)
                .child(icon("alert", px(14.), t.error))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(errors),
                )
        }))
        .collect();
        let custom_section = section("CUSTOM THEMES", custom_rows, t);

        vec![appearance_section, interface_section, custom_section]
    }

    fn plugins(&self, t: &Theme, cx: &Context<Self>) -> Div {
        let enabled = &self.settings.plugins_enabled;
        let mut rows = vec![];
        for (i, (id, p)) in self.plugins.iter().enumerate() {
            let p = match p {
                Ok(p) => p,
                Err(e) => {
                    rows.push(row(id.clone(), format!("Can't load: {e}"), t).child(icon(
                        "alert",
                        px(14.),
                        t.error,
                    )));
                    continue;
                }
            };
            let m = &p.manifest;
            let on = enabled.contains(&p.id);
            let status = if plugins::running(&p.id) {
                Some("Running".into())
            } else {
                plugins::exited(&p.id).filter(|_| on)
            };
            let by = (!m.author.is_empty()).then(|| format!("by {}", m.author));
            let detail = [Some(m.description.clone()), by, status]
                .into_iter()
                .flatten()
                .filter(|d| !d.is_empty());
            let id = p.id.clone();
            let switch =
                toggle(("plugin", i), on, t).on_click(cx.listener(move |this, _, _, cx| {
                    let id = id.clone();
                    this.update(cx, move |s| {
                        if on {
                            s.plugins_enabled.retain(|p| *p != id)
                        } else {
                            s.plugins_enabled.push(id)
                        }
                    });
                    crate::plugins_changed(&this.engine, cx);
                }));
            rows.push(
                row(
                    format!("{} {}", m.name, m.version),
                    detail.collect::<Vec<_>>().join(" · "),
                    t,
                )
                .child(switch),
            );
            rows.extend(
                m.contributes
                    .settings
                    .iter()
                    .map(|set| self.plugin_setting(p, set, t, cx)),
            );
        }
        let empty = rows.is_empty().then(|| {
            row(
                "No plugins",
                "Open a .torrieplugin file or an install link to add one",
                t,
            )
        });
        let footer = row(
            "Plugins folder",
            "Plugins run as you; only switch on ones you trust",
            t,
        )
        .child(
            button("plugins-folder", "Show in Finder", t, false)
                .on_click(|_, _, cx| cx.reveal_path(&plugins::dir())),
        )
        .child(
            button("plugins-reload", "Reload", t, false).on_click(cx.listener(|this, _, _, cx| {
                // Restarts every plugin process too, so edits to a plugin take effect.
                plugins::stop_all();
                crate::plugins_changed(&this.engine, cx);
                this.plugins = plugins::list();
                cx.notify();
            })),
        );
        section(
            "PLUGINS",
            rows.into_iter().chain(empty).chain([footer]).collect(),
            t,
        )
    }

    /// One of a plugin's settings, indented under it.
    fn plugin_setting(&self, p: &Plugin, set: &Setting, t: &Theme, cx: &Context<Self>) -> Div {
        let value = plugins::text(&plugins::value(&p.id, set, &self.settings));
        let (id, key) = (p.id.clone(), set.key.clone());
        let el_id = SharedString::from(format!("setting-{id}-{key}"));
        match set.kind {
            Kind::Boolean => {
                let on = value == "true";
                row(set.title.clone(), set.description.clone(), t)
                    .pl_8()
                    .child(
                        toggle(el_id, on, t).on_click(cx.listener(move |this, _, _, cx| {
                            this.set_plugin(id.clone(), key.clone(), Value::Bool(!on), cx)
                        })),
                    )
            }
            Kind::String => row(set.title.clone(), set.description.clone(), t)
                .pl_8()
                .child(self.input(Target::Plugin(id, key), "", true, t, cx)),
            Kind::Folder => {
                let detail = if value.is_empty() {
                    set.description.clone()
                } else {
                    value
                };
                row(set.title.clone(), detail, t).pl_8().child(
                    button(el_id, "Choose…", t, false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let (id, key) = (id.clone(), key.clone());
                            this.choose_folder(cx, move |this, dir, cx| {
                                let dir = Value::String(dir.to_string_lossy().into_owned());
                                this.set_plugin(id, key, dir, cx)
                            })
                        },
                    )),
                )
            }
        }
    }

    fn rule_field(text: &str, cx: &mut Context<Self>) -> Entity<TextField> {
        cx.new(|cx| TextField::new(text, "Words to match", cx).only(|_| true, 500))
    }

    fn edit_feed(&mut self, original: Option<Feed>, cx: &mut Context<Self>) {
        let url = original
            .as_ref()
            .map(|f| f.url.as_str())
            .unwrap_or_default();
        self.feed =
            vec![cx.new(|cx| TextField::new(url, "https://…/rss", cx).only(|_| true, 2000))];
        if let Some(f) = &original {
            for rule in f.rules() {
                self.feed.push(Self::rule_field(rule, cx));
            }
        }
        self.editing = original;
        self.feed_error = None;
        cx.notify();
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        self.editing = None;
        self.feed.clear();
        self.feed_error = None;
        cx.notify();
    }

    fn save_feed(&mut self, cx: &mut Context<Self>) {
        let Some((url, fields)) = self.feed.split_first() else {
            return;
        };
        let mut rules = fields
            .iter()
            .map(|f| f.read(cx).text().trim().to_owned())
            .filter(|s| !s.is_empty());
        let feed = Feed {
            url: url.read(cx).text().trim().to_owned(),
            filter: rules.next().unwrap_or_default(),
            additional_rules: rules.collect(),
        };
        self.feed_error = None;
        let result = self.engine.try_update_settings(|s| {
            if let Some(original) = &self.editing {
                if let Some(entry) = s.rss_feeds.iter_mut().find(|f| *f == original) {
                    *entry = feed;
                } else {
                    self.feed_error = Some("Feed changed elsewhere. Cancel and reopen it.".into());
                }
            } else {
                s.rss_feeds.push(feed);
            }
        });
        self.settings = self.engine.settings();
        if let Err(e) = result {
            self.feed_error = Some(e.to_string());
        } else if self.feed_error.is_none() {
            self.close_editor(cx);
        }
        cx.notify();
    }

    fn rss(&self, t: &Theme, cx: &Context<Self>) -> Vec<Div> {
        if self.feed.is_empty() {
            let feeds = &self.settings.rss_feeds;
            let mut rows = vec![
                row(
                    if feeds.is_empty() {
                        "No feeds yet"
                    } else {
                        "Subscriptions"
                    },
                    "Checks for new items every 15 minutes",
                    t,
                )
                .child(
                    button("feed-add", "Add Feed", t, true)
                        .on_click(cx.listener(|this, _, _, cx| this.edit_feed(None, cx))),
                ),
            ];
            for (i, feed) in feeds.iter().enumerate() {
                let original = feed.clone();
                let url = feed.url.clone();
                let rules = feed.rules().collect::<Vec<_>>();
                let summary = if rules.is_empty() {
                    "All new items".into()
                } else {
                    rules.join("  OR  ")
                };
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(div().truncate().text_size(px(13.)).child(feed.url.clone()))
                                .child(div().truncate().text_color(t.muted).child(summary))
                                .child(
                                    div()
                                        .text_color(t.muted)
                                        .child(self.engine.rss.status(&feed.url)),
                                ),
                        )
                        .child(
                            button(("feed-edit", i), "Edit", t, false).on_click(cx.listener(
                                move |this, _, _, cx| this.edit_feed(Some(original.clone()), cx),
                            )),
                        )
                        .child(
                            icon_button(("feed-remove", i), "x", t)
                                .tooltip(tip("Remove feed"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update(cx, |s| s.rss_feeds.retain(|f| f.url != url))
                                })),
                        ),
                );
            }
            return vec![section("RSS feeds", rows, t)];
        }
        let editing = self.editing.is_some();
        let mut rows = vec![
            row("Feed URL", "RSS or Atom over HTTP or HTTPS", t).child(self.input(
                Target::FeedField(0),
                "",
                true,
                t,
                cx,
            )),
        ];
        rows.push(row("Download rules", "A title must contain every word in at least one rule. Leave rules empty to download all new items.", t)
            .child(button("rule-add", "Add Rule", t, false).on_click(cx.listener(|this, _, _, cx| {
                this.feed.push(Self::rule_field("", cx));
                cx.notify();
            }))));
        for i in 1..self.feed.len() {
            rows.push(
                row(format!("Rule {i}"), "", t)
                    .child(self.input(Target::FeedField(i), "", true, t, cx))
                    .child(
                        icon_button(("rule-remove", i), "x", t)
                            .tooltip(tip("Remove rule"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.feed.remove(i);
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(error) = &self.feed_error {
            rows.push(div().px_4().py_3().text_color(t.error).child(error.clone()));
        }
        rows.push(
            row("New items only", "The first check skips existing items.", t)
                .child(
                    button("feed-cancel", "Cancel", t, false)
                        .on_click(cx.listener(|this, _, _, cx| this.close_editor(cx))),
                )
                .child(
                    button(
                        "feed-save",
                        if editing { "Save" } else { "Add Feed" },
                        t,
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.save_feed(cx))),
                ),
        );
        vec![section(
            if editing { "Edit feed" } else { "New feed" },
            rows,
            t,
        )]
    }

    /// Asks for a folder and hands it to `chosen`.
    fn choose_folder(
        &mut self,
        cx: &mut Context<Self>,
        chosen: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = paths.await
                && let Some(dir) = paths.pop()
            {
                this.update(cx, |this, cx| chosen(this, dir, cx)).ok();
            }
        })
        .detach();
    }
}

impl Render for Preferences {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(window, cx);
        self.add_plugin_fields(window, cx);
        self.focused = (self
            .fields
            .iter()
            .chain(self.plugin_fields.iter().map(|(_, f)| f))
            .chain(&self.feed)
            .chain(std::iter::once(&self.font_search)))
        .find(|f| f.read(cx).focus_handle().is_focused(window))
        .map(|f| f.entity_id());
        // Follows `tab` and `appearance` wherever they're set; set() is a no-op unless the target changes.
        self.tab_pill.set(self.tab as f32, 240, t.motion);
        self.appearance_pill.set(
            appearance_ix(self.settings.appearance) as f32,
            240,
            t.motion,
        );
        if self.tab_pill.moving() || self.appearance_pill.moving() {
            window.request_animation_frame();
        }
        if let Some(ix) = self.picker_scroll_pending {
            if self.picker_scroll.bounds().size.height > px(0.) {
                self.picker_scroll.scroll_to_item(ix);
                self.picker_scroll_pending = None;
            } else {
                window.request_animation_frame();
            }
        }
        let s = &self.settings;
        let port_detail = match self.engine.listen_port() {
            Some(p) if p != s.peer_port => {
                format!("Port {} was busy; listening on {p}", s.peer_port)
            }
            Some(p) => format!("Listening on {p}"),
            None => "Not listening".into(),
        };

        let general =
            || {
                section(
                    "GENERAL",
                    vec![
                        row(
                            "Show in menu bar",
                            "Keeps Torrie running when its window is closed",
                            &t,
                        )
                        .child(self.switch(
                            "menu-bar",
                            s.menu_bar,
                            &t,
                            cx,
                            |s, v| s.menu_bar = v,
                        )),
                        row(
                            "Open at login",
                            "Starts Torrie when you log in to your Mac",
                            &t,
                        )
                        .child(self.switch(
                            "login",
                            s.open_at_login,
                            &t,
                            cx,
                            |s, v| s.open_at_login = v,
                        )),
                        row(
                            "Start in the menu bar only",
                            "Opens without its window, from login or Finder",
                            &t,
                        )
                        .child(self.switch(
                            "menu-bar-mode",
                            s.menu_bar_mode,
                            &t,
                            cx,
                            |s, v| s.menu_bar_mode = v,
                        )),
                        row(
                            "Ask before quitting",
                            "When transfers are still downloading",
                            &t,
                        )
                        .child(self.switch(
                            "confirm-quit",
                            s.confirm_quit,
                            &t,
                            cx,
                            |s, v| s.confirm_quit = v,
                        )),
                        row(
                            "Check for updates automatically",
                            format!("Torrie {}", env!("CARGO_PKG_VERSION")),
                            &t,
                        )
                        .child(button("check-updates", "Check Now", &t, false).on_click(
                            |_, _, cx| cx.dispatch_action(&crate::window::CheckForUpdates),
                        ))
                        .child(self.switch(
                            "updates",
                            s.check_updates,
                            &t,
                            cx,
                            |s, v| s.check_updates = v,
                        )),
                    ]
                    .into_iter()
                    .chain(self.default_app_row(&t, cx))
                    .collect(),
                    &t,
                )
            };
        let transfers = || {
            section(
                "TRANSFERS",
                vec![
                    row("Download to", s.download_dir.display().to_string(), &t).child(
                        button("choose", "Choose…", &t, false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.choose_folder(cx, |this, dir, cx| {
                                    this.update(cx, |s| s.download_dir = dir)
                                })
                            },
                        )),
                    ),
                    row(
                        "Choose files before adding",
                        "Shows the Add window for torrents and magnet links you open",
                        &t,
                    )
                    .child(self.switch(
                        "add-window",
                        s.add_window,
                        &t,
                        cx,
                        |s, v| s.add_window = v,
                    )),
                    row("Start transfers when added", "Off adds them paused", &t).child(
                        self.switch("start-added", s.start_added, &t, cx, |s, v| {
                            s.start_added = v
                        }),
                    ),
                    row(
                        "Watch folder",
                        format!("Adds .torrent files saved to {}", s.watch_dir.display()),
                        &t,
                    )
                    .child(
                        button("watch-choose", "Choose…", &t, false).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.choose_folder(cx, |this, dir, cx| {
                                    this.update(cx, |s| {
                                        s.watch_dir = dir;
                                        s.watch_enabled = true;
                                    })
                                })
                            },
                        )),
                    )
                    .child(self.switch(
                        "watch",
                        s.watch_enabled,
                        &t,
                        cx,
                        |s, v| s.watch_enabled = v,
                    )),
                    row(
                        "Download queue",
                        "Downloads at once; new ones wait their turn",
                        &t,
                    )
                    .child(self.field(Field::QueueSize, "", s.queue_enabled, &t, cx))
                    .child(self.switch(
                        "queue",
                        s.queue_enabled,
                        &t,
                        cx,
                        |s, v| s.queue_enabled = v,
                    )),
                    row("Peers per torrent", "Applies to newly added torrents", &t)
                        .child(self.field(Field::Peers, "", true, &t, cx)),
                    row(
                        "Watch while downloading",
                        "Play buttons on video and audio in the Files tab",
                        &t,
                    )
                    .child(self.switch(
                        "streaming",
                        s.streaming,
                        &t,
                        cx,
                        |s, v| s.streaming = v,
                    )),
                    row(
                        "Keep Mac awake while downloading",
                        "Your Mac won't sleep on its own until downloads finish",
                        &t,
                    )
                    .child(self.switch(
                        "keep-awake",
                        s.keep_awake,
                        &t,
                        cx,
                        |s, v| s.keep_awake = v,
                    )),
                    row(
                        "Notify when downloads finish",
                        "Shows a notification for each finished download",
                        &t,
                    )
                    .child({
                        let on = s.notify_done;
                        toggle("notify-done", on, &t).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.update(cx, |s| s.notify_done = !on);
                                if !on {
                                    crate::macos::ensure_notifications();
                                }
                            },
                        ))
                    }),
                ],
                &t,
            )
        };
        let bandwidth = || {
            let (alt, sched) = (s.alt_speed_enabled, s.alt_speed_time_enabled);
            let days = div()
                .flex()
                .gap_1()
                .when(!sched, |d| d.opacity(DISABLED))
                .children(
                    ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, day)| {
                            let on = s.alt_speed_days & (1 << i) != 0;
                            div()
                                .id(("day", i))
                                .w(px(30.))
                                .h(px(24.))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(t.r_md())
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .when(on, |d| d.bg(t.accent).text_color(t.on_accent()))
                                .when(!on, |d| {
                                    d.bg(t.elevated).text_color(t.text).hover(|d| d.bg(t.hover))
                                })
                                .child(day)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update(cx, |s| s.alt_speed_days ^= 1 << i)
                                }))
                        }),
                );
            vec![
                section(
                    "SPEED LIMITS",
                    vec![
                        row("Download", "", &t)
                            .child(self.field(Field::Down, "kB/s", s.speed_limit_down_enabled, &t, cx))
                            .child(self.switch("down", s.speed_limit_down_enabled, &t, cx, |s, v| {
                                s.speed_limit_down_enabled = v
                            })),
                        row("Upload", "", &t)
                            .child(self.field(Field::Up, "kB/s", s.speed_limit_up_enabled, &t, cx))
                            .child(self.switch("up", s.speed_limit_up_enabled, &t, cx, |s, v| {
                                s.speed_limit_up_enabled = v
                            })),
                    ],
                    &t,
                ),
                section(
                    "ALTERNATIVE LIMITS",
                    vec![
                        row(
                            "Use alternative limits",
                            "Replace the limits above while on; the gauge in the sidebar switches them too",
                            &t,
                        )
                        .child(self.switch("alt", alt, &t, cx, |s, v| s.alt_speed_enabled = v)),
                        row("Download", "", &t).child(self.field(Field::AltDown, "kB/s", alt, &t, cx)).child(no_switch()),
                        row("Upload", "", &t).child(self.field(Field::AltUp, "kB/s", alt, &t, cx)).child(no_switch()),
                    ],
                    &t,
                ),
                section(
                    "SCHEDULE",
                    vec![
                        row("Turn on alternative limits automatically", "Between these times on the chosen days", &t)
                            .child(self.switch("alt-time", sched, &t, cx, |s, v| s.alt_speed_time_enabled = v)),
                        row("From", "", &t).child(self.field(Field::AltBegin, "", sched, &t, cx)).child(no_switch()),
                        row("To", "", &t).child(self.field(Field::AltEnd, "", sched, &t, cx)).child(no_switch()),
                        row("Days", "", &t).child(days).child(no_switch()),
                    ],
                    &t,
                ),
            ]
        };
        let seeding = || {
            section(
                "SEEDING",
                vec![
                    row(
                        "Stop seeding at ratio",
                        "Uploaded ÷ size, counted since launch",
                        &t,
                    )
                    .child(self.field(Field::Ratio, "", s.ratio_limit_enabled, &t, cx))
                    .child(self.switch(
                        "ratio",
                        s.ratio_limit_enabled,
                        &t,
                        cx,
                        |s, v| s.ratio_limit_enabled = v,
                    )),
                    row("Stop seeding after", "Minutes spent seeding, in all", &t)
                        .child(self.field(
                            Field::SeedTime,
                            "min",
                            s.seed_time_limit_enabled,
                            &t,
                            cx,
                        ))
                        .child(self.switch(
                            "seed-time",
                            s.seed_time_limit_enabled,
                            &t,
                            cx,
                            |s, v| s.seed_time_limit_enabled = v,
                        )),
                ],
                &t,
            )
        };
        let network = || {
            section(
                "NETWORK",
                vec![
                    row("Peer listening port", port_detail, &t).child(self.field(
                        Field::Port,
                        "",
                        !s.random_port,
                        &t,
                        cx,
                    )),
                    row("Randomize port at launch", "Picks a new one each time", &t).child(
                        self.switch("random-port", s.random_port, &t, cx, |s, v| {
                            s.random_port = v
                        }),
                    ),
                    row(
                        "Map port with UPnP",
                        "Lets peers reach you through your router",
                        &t,
                    )
                    .child(self.switch(
                        "upnp",
                        s.port_forwarding,
                        &t,
                        cx,
                        |s, v| s.port_forwarding = v,
                    )),
                    row(
                        "Use µTP",
                        "Peer connections over UDP that make way for your other traffic",
                        &t,
                    )
                    .child(self.switch("utp", s.utp, &t, cx, |s, v| s.utp = v)),
                    row("Use DHT", "Finds peers without a tracker", &t).child(self.switch(
                        "dht",
                        s.dht,
                        &t,
                        cx,
                        |s, v| s.dht = v,
                    )),
                    row(
                        "Use local peer discovery",
                        "Finds peers on your own network",
                        &t,
                    )
                    .child(self.switch("lsd", s.lsd, &t, cx, |s, v| s.lsd = v)),
                    row(
                        "Block peers on a blocklist",
                        match self.engine.blocklist_size() {
                            0 => "Downloaded weekly; takes effect when Torrie restarts".into(),
                            n => format!("{n} address ranges blocked"),
                        },
                        &t,
                    )
                    .child(self.switch(
                        "blocklist",
                        s.blocklist_enabled,
                        &t,
                        cx,
                        |s, v| s.blocklist_enabled = v,
                    )),
                    row("Blocklist URL", "P2P format, plain or gzipped", &t).child(self.field(
                        Field::BlocklistUrl,
                        "",
                        s.blocklist_enabled,
                        &t,
                        cx,
                    )),
                    row(
                        "Remote control",
                        "Web remote and API for plugins, scripts and other apps",
                        &t,
                    )
                    .child(self.field(Field::RpcPort, "", s.rpc_enabled, &t, cx))
                    .child(self.switch(
                        "rpc",
                        s.rpc_enabled,
                        &t,
                        cx,
                        |s, v| s.rpc_enabled = v,
                    )),
                    row(
                        "Allow other devices",
                        "Phones, Docker and other computers on your network, with the password",
                        &t,
                    )
                    .child(self.switch("lan", s.rpc_lan, &t, cx, |s, v| s.rpc_lan = v)),
                ]
                .into_iter()
                .chain(s.rpc_lan.then(|| {
                    let password = s.rpc_password.clone();
                    row(
                        "Password",
                        format!(
                            "{password} · any username · sent unencrypted, so trusted networks only"
                        ),
                        &t,
                    )
                    .child(
                        button("rpc-copy", "Copy", &t, false).on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(password.clone()))
                        }),
                    )
                    .child(button("rpc-new", "New", &t, false).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.update(cx, |s| s.rpc_password = crate::rpc::new_password())
                        },
                    )))
                }))
                .chain(s.rpc_enabled.then(|| {
                    let host = s.rpc_lan.then(lan_ip).flatten();
                    let url = format!(
                        "http://{}:{}",
                        host.as_deref().unwrap_or("localhost"),
                        s.rpc_port
                    );
                    let detail = if host.is_some() {
                        format!("{url} in any browser on your network")
                    } else {
                        format!("{url} in a browser on this Mac")
                    };
                    row("Web remote", detail, &t).child(
                        button("rpc-open", "Open", &t, false)
                            .on_click(move |_, _, cx| cx.open_url(&url)),
                    )
                }))
                .collect(),
                &t,
            )
        };
        let body = match self.tab {
            0 => vec![general(), transfers(), seeding()],
            1 => self.appearance(&t, window, cx),
            2 => bandwidth(),
            3 => vec![network()],
            RSS_TAB => self.rss(&t, cx),
            _ => vec![self.plugins(&t, cx)],
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(Self::picker_key))
            // Clicking anywhere outside a field ends its edit (blur commits it).
            .on_mouse_down(MouseButton::Left, |_, window, _| window.blur())
            .bg(t.bg)
            .font_family(t.font.clone())
            .text_size(px(12.))
            .text_color(t.text)
            .child(
                drag_region(px(52.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(13.))
                    .child("Settings"),
            )
            .child(
                // Same as the inspector's: the selected fill slides inside the track.
                div()
                    .mx_6()
                    .mb_4()
                    .p(px(3.))
                    .rounded(t.r_lg())
                    .bg(t.elevated)
                    .border_1()
                    .border_color(t.border)
                    .child(
                        div()
                            .relative()
                            .flex()
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left(relative(self.tab_pill.value() / TABS.len() as f32))
                                    .w(relative(1.0 / TABS.len() as f32))
                                    .rounded(t.r_md())
                                    .bg(t.raised(t.surface))
                                    .border_1()
                                    .border_color(t.border_strong)
                                    .shadow(t.lift()),
                            )
                            .children(TABS.iter().enumerate().map(|(i, &label)| {
                                let on = self.tab == i;
                                div()
                                    .id(label)
                                    .flex_1()
                                    .h(px(26.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(t.r_md())
                                    .text_size(px(11.5))
                                    .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                                    .when(!on, |d| {
                                        d.text_color(t.muted).hover(|s| s.text_color(t.text))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.close_picker(false, window, cx);
                                        window.blur();
                                        this.tab = i;
                                        cx.notify();
                                    }))
                            })),
                    ),
            )
            .child(
                div()
                    .id(("prefs", self.tab))
                    .flex_1()
                    .overflow_y_scroll()
                    .px_6()
                    .pb_6()
                    .flex()
                    .flex_col()
                    .gap_5()
                    .children(body)
                    .when(self.engine.needs_restart(), |d| {
                        d.child(
                            div()
                                .p_3()
                                .rounded(t.r_lg())
                                .flex()
                                .gap_2()
                                .bg(t.tint(t.checking))
                                .text_color(t.checking)
                                .child(icon("info", px(14.), t.checking))
                                .child("Restart Torrie to apply network changes."),
                        )
                    }),
            )
            .when(self.open_picker.is_some(), |d| {
                // Clicking anywhere outside the open picker closes it without activating what's underneath.
                d.child(
                    deferred(
                        div()
                            .id("picker-backdrop")
                            .occlude()
                            .absolute()
                            .inset_0()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    this.close_picker(false, window, cx);
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, _, window, cx| {
                                    this.close_picker(false, window, cx);
                                }),
                            ),
                    )
                    .with_priority(1),
                )
            })
    }
}

fn section(title: &'static str, rows: Vec<Div>, t: &Theme) -> Div {
    let n = rows.len();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .pl_1()
                .text_size(px(10.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.faint)
                .child(title),
        )
        .child(
            div()
                .rounded(t.r_xl())
                .bg(t.surface)
                .border_1()
                .border_color(t.border)
                .shadow(t.lift())
                .children(
                    rows.into_iter()
                        .enumerate()
                        .map(|(i, r)| r.when(i + 1 < n, |r| r.border_b_1().border_color(t.border))),
                ),
        )
}

/// This Mac's address on the network: the interface a route out would use (connecting UDP sends nothing).
fn lan_ip() -> Option<String> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

fn row(label: impl Into<SharedString>, detail: impl Into<SharedString>, t: &Theme) -> Div {
    let detail = detail.into();
    div().flex().items_center().gap_4().px_4().py_3().child(
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(3.))
            .child(div().text_size(px(13.)).child(label.into()))
            .when(!detail.is_empty(), |d| {
                d.child(
                    div()
                        .text_size(px(11.5))
                        .line_height(px(15.))
                        .text_color(t.muted)
                        .child(detail),
                )
            }),
    )
}

/// Holds the switch column in a row without one, so its control lines up with the rows that have one.
fn no_switch() -> Div {
    div().w(px(34.)).flex_none()
}

/// The theme's own colors (they are the content here, so no tokens): sidebar, two transfers, accent.
fn preview(th: &Theme, compact: bool) -> Div {
    let sidebar_w = if compact { 0.30 } else { 0.28 };
    let line_h = if compact { 1.5 } else { 2.0 };
    let pad = if compact { 2.0 } else { 3.0 };
    let line = |w: f32, c: Hsla| div().h(px(line_h)).w(relative(w)).rounded_full().bg(c);
    div()
        .flex()
        .bg(th.bg)
        .child(
            div()
                .w(relative(sidebar_w))
                .h_full()
                .p(px(pad))
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(if compact { 1.5 } else { 2.0 }))
                .bg(th.sidebar)
                .child(line(0.75, th.accent))
                .child(line(0.90, th.faint))
                .child(line(0.55, th.faint)),
        )
        .child(
            div()
                .flex_1()
                .h_full()
                .p(px(pad))
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(if compact { 2.5 } else { 3.0 }))
                .children([(0.7, th.down), (0.35, th.up)].map(|(f, c)| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.5))
                        .when(!compact, |d| d.child(line(0.72, th.text.opacity(0.75))))
                        .child(
                            div()
                                .h(px(2.0))
                                .w_full()
                                .rounded_full()
                                .bg(th.elevated)
                                .child(div().h_full().w(relative(f)).rounded_full().bg(c)),
                        )
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(parse_time("9"), Some(540));
        assert_eq!(parse_time("9:30"), Some(570));
        assert_eq!(parse_time("0930"), Some(570));
        assert_eq!(parse_time("23:59"), Some(1439));
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("9:60"), None);
        assert_eq!(hhmm(570), "09:30");
    }

    #[test]
    fn font_filtering_and_selection() {
        let installed: Vec<SharedString> = ["Figtree", "Helvetica Neue", "Menlo"]
            .into_iter()
            .map(Into::into)
            .collect();

        let all = filter_fonts("", "Figtree", &installed);
        assert_eq!(
            all,
            vec![
                FontChoice::ThemeDefault,
                FontChoice::System,
                FontChoice::Family("Figtree".into()),
                FontChoice::Family("Helvetica Neue".into()),
                FontChoice::Family("Menlo".into()),
            ]
        );

        // Matches installed font case-insensitively.
        assert_eq!(
            filter_fonts("helv", "Figtree", &installed),
            vec![FontChoice::Family("Helvetica Neue".into())]
        );

        // Matches Theme default by either "default" or the theme's own font name.
        assert_eq!(
            filter_fonts("fig", "Figtree", &installed),
            vec![
                FontChoice::ThemeDefault,
                FontChoice::Family("Figtree".into()),
            ]
        );

        // Matches System (SF Pro).
        assert_eq!(
            filter_fonts("sf pro", "Figtree", &installed),
            vec![FontChoice::System]
        );

        // Empty result for unmatched query.
        assert!(filter_fonts("zzzz-no-font", "Figtree", &installed).is_empty());

        // Setting round-trip.
        assert_eq!(FontChoice::ThemeDefault.to_setting(), None);
        assert!(FontChoice::ThemeDefault.is_selected(None));
        assert!(!FontChoice::ThemeDefault.is_selected(Some(SYSTEM_FONT)));
        assert_eq!(
            FontChoice::System.to_setting().as_deref(),
            Some(SYSTEM_FONT)
        );
        assert!(FontChoice::System.is_selected(Some(SYSTEM_FONT)));
        let menlo = FontChoice::Family("Menlo".into());
        assert_eq!(menlo.to_setting().as_deref(), Some("Menlo"));
        assert!(menlo.is_selected(Some("Menlo")));
    }

    #[test]
    fn keyboard_navigation_helpers() {
        assert_eq!(step_highlight(0, 0, "down"), 0);
        assert_eq!(step_highlight(0, 4, "up"), 0);
        assert_eq!(step_highlight(0, 4, "down"), 1);
        assert_eq!(step_highlight(3, 4, "down"), 3);
        assert_eq!(step_highlight(2, 4, "home"), 0);
        assert_eq!(step_highlight(0, 4, "end"), 3);
        assert_eq!(step_highlight(99, 4, "up"), 2);

        assert_eq!(step_accent(None, -1), None);
        assert_eq!(step_accent(None, 1).as_deref(), Some(ACCENTS[0]));
        assert_eq!(step_accent(Some(ACCENTS[0]), -1), None);
        assert_eq!(
            step_accent(Some(ACCENTS[ACCENTS.len() - 1]), 1).as_deref(),
            Some(ACCENTS[ACCENTS.len() - 1])
        );
        // Case-insensitive match and fallback for custom hex.
        assert_eq!(
            step_accent(Some(&ACCENTS[0].to_uppercase()), 1).as_deref(),
            Some(ACCENTS[1])
        );
        assert_eq!(step_accent(Some("#123456"), 1).as_deref(), Some(ACCENTS[0]));
    }
}
