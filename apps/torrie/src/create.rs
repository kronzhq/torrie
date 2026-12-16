//! The Create Torrent window: makes a .torrent of a file or folder, and seeds it.

use std::{path::PathBuf, sync::Arc};

use gpui::{
    App, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, PathPromptOptions, Window, div,
    prelude::*, px,
};
use librqbit::{AddTorrent, CreateTorrentOptions, create_torrent, spawn_utils::BlockingSpawner};

use crate::{
    engine::Engine,
    field::TextField,
    theme::{self, Theme, button, checkbox, icon},
    window::drag_region,
};

/// Asks for a file or folder, then opens the window for it.
pub fn start(engine: Arc<Engine>, cx: &mut App) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: true,
        multiple: false,
        prompt: Some("Choose".into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(mut paths))) = paths.await
            && let Some(source) = paths.pop()
        {
            _ = cx.update(|cx| open(engine, source, cx));
        }
    })
    .detach();
}

fn open(engine: Arc<Engine>, source: PathBuf, cx: &mut App) {
    cx.activate(true);
    _ = cx.open_window(
        crate::window_options("Create Torrent", 480., 260., (400., 260.), cx),
        |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                focus.focus(window);
                CreateWindow {
                    engine,
                    source,
                    trackers: cx
                        .new(|cx| TextField::new("", "udp://tracker.example:1337/announce", cx)),
                    seed: true,
                    busy: false,
                    error: None,
                    focus,
                }
            })
        },
    );
}

pub struct CreateWindow {
    engine: Arc<Engine>,
    source: PathBuf,
    trackers: Entity<TextField>,
    /// Adds the new torrent to the transfers, seeding from `source`.
    seed: bool,
    /// Hashing.
    busy: bool,
    error: Option<String>,
    focus: FocusHandle,
}

/// Tracker URLs from text separated by spaces, commas or newlines.
fn parse_trackers(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

impl CreateWindow {
    fn name(&self) -> String {
        self.source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    /// Asks where to save the .torrent, hashes the data, saves it and, with `seed`, adds it.
    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name();
        let dir = self.source.parent().map(PathBuf::from).unwrap_or_default();
        let save = cx.prompt_for_new_path(&dir, Some(&format!("{name}.torrent")));
        let trackers = parse_trackers(self.trackers.read(cx).text());
        let (engine, source, seed) = (self.engine.clone(), self.source.clone(), self.seed);
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = save.await else {
                return;
            };
            _ = this.update(cx, |this, cx| {
                (this.busy, this.error) = (true, None);
                cx.notify();
            });
            let src = source.clone();
            let made = engine.runtime().spawn(async move {
                let opts = CreateTorrentOptions {
                    trackers,
                    ..Default::default()
                };
                crate::storage::check_output(&src, &path)?;
                let before = crate::storage::snapshot(&src)?;
                let t = create_torrent(&src, opts, &BlockingSpawner::new(1)).await?;
                anyhow::ensure!(
                    before == crate::storage::snapshot(&src)?,
                    "Source changed during hashing"
                );
                let bytes = t.as_bytes()?;
                crate::storage::check_output(&src, &path)?;
                crate::engine::write_atomic(&path, &bytes, false)?;
                anyhow::Ok(bytes)
            });
            let res = made.await.map_err(anyhow::Error::from).and_then(|r| r);
            _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(bytes) => {
                        if seed {
                            let dir = source.parent().map(PathBuf::from);
                            let add = AddTorrent::from_bytes(bytes);
                            engine.add(add, this.name(), dir, false, false);
                        }
                        cx.defer(move |cx| {
                            _ = handle.update(cx, |_, window, _| window.remove_window());
                        });
                    }
                    Err(e) => this.error = Some(format!("{e:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev.keystroke.key.as_str() {
            "enter" => self.create(window, cx),
            "escape" => window.remove_window(),
            _ => {}
        }
    }
}

impl Render for CreateWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(window, cx);
        let focused = self.trackers.read(cx).focus_handle().is_focused(window);
        div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg)
            .font_family(t.font.clone())
            .text_size(px(12.))
            .text_color(t.text)
            .child(drag_region(px(44.)))
            .child(
                div()
                    .px_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .flex_1()
                    .child(
                        div()
                            .text_size(px(14.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Create Torrent"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon("folder", px(14.), t.faint))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(self.source.display().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .text_color(t.muted)
                            .child("Trackers (optional, separated by spaces)"),
                    )
                    .child(
                        div()
                            .h(px(28.))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded(t.r_md())
                            .bg(t.elevated)
                            .border_1()
                            .border_color(if focused { t.accent } else { t.border })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(self.trackers.clone()),
                            ),
                    )
                    .when_some(self.error.clone(), |d, e| {
                        d.child(div().text_color(t.error).child(e))
                    }),
            )
            .child(
                div()
                    .px_5()
                    .py_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .border_t_1()
                    .border_color(t.border)
                    .child(
                        div()
                            .id("seed")
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(checkbox("seed-box", self.seed, &t))
                            .child(div().text_color(t.muted).child("Start seeding"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.seed = !this.seed;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        button("cancel", "Cancel", &t, false)
                            .on_click(|_, window, _| window.remove_window()),
                    )
                    .child(
                        button(
                            "create",
                            if self.busy {
                                "Creating…"
                            } else {
                                "Create…"
                            },
                            &t,
                            true,
                        )
                        .when(self.busy, |d| d.opacity(theme::DISABLED))
                        .on_click(cx.listener(|this, _, window, cx| this.create(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn trackers() {
        assert_eq!(
            super::parse_trackers(" udp://a:1/announce, https://b/announce\nudp://c:2 "),
            ["udp://a:1/announce", "https://b/announce", "udp://c:2"]
        );
        assert!(super::parse_trackers("  ").is_empty());
    }
}
