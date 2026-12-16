//! Standalone search commands work even when the transfer list is empty.
use std::{sync::Arc, time::Duration};

use gpui::{App, Context, Entity, FontWeight, KeyDownEvent, Window, div, prelude::*, px};
use librqbit::AddTorrent;
use serde::Deserialize;
use serde_json::json;

use crate::{
    engine::Engine,
    field::TextField,
    plugins::{self, Command},
    theme::{Theme, button},
    window::drag_region,
};

pub fn open(engine: Arc<Engine>, plugin: String, command: Command, cx: &mut App) {
    let options = crate::window_options("Torrent Search", 660., 520., (420., 300.), cx);
    if let Err(e) = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let query =
                cx.new(|cx| TextField::new("", "Enter a torrent title", cx).only(|_| true, 200));
            query.read(cx).focus_handle().focus(window);
            Search {
                engine: engine.clone(),
                plugin,
                command,
                query,
                busy: false,
                status: String::new(),
                hits: Vec::new(),
            }
        })
    }) {
        engine.report(format!("Opening search: {e}"));
    }
}

#[derive(Deserialize)]
struct Hit {
    title: String,
    #[serde(default)]
    detail: String,
    url: String,
    #[serde(skip)]
    queued: bool,
}

fn results(value: serde_json::Value) -> anyhow::Result<Vec<Hit>> {
    let hits: Vec<Hit> = serde_json::from_value(value)?;
    anyhow::ensure!(hits.len() <= 100, "Too many search results");
    for hit in &hits {
        let url = url::Url::parse(&hit.url)?;
        anyhow::ensure!(
            !hit.title.trim().is_empty()
                && ((hit.url.starts_with("https://") && url.has_host())
                    || (hit.url.starts_with("magnet:?")
                        && librqbit::Magnet::parse(&hit.url)
                            .ok()
                            .and_then(|m| m.as_id20())
                            .is_some())),
            "Expected a torrent title and HTTPS or magnet link"
        );
    }
    Ok(hits)
}

struct Search {
    engine: Arc<Engine>,
    plugin: String,
    command: Command,
    query: Entity<TextField>,
    busy: bool,
    status: String,
    hits: Vec<Hit>,
}

impl Search {
    fn submit(&mut self, cx: &mut Context<Self>) {
        let query = self.query.read(cx).text().trim().to_owned();
        if self.busy || query.is_empty() {
            return;
        }
        self.busy = true;
        self.hits.clear();
        self.status = format!("Searching for “{query}”…");
        cx.notify();
        let request = self.engine.runtime().spawn(plugins::request(
            self.plugin.clone(),
            "search.query",
            json!({"command": self.command.id, "query": query}),
            Duration::from_secs(30),
        ));
        cx.spawn(async move |this, cx| {
            let response = request
                .await
                .map_err(anyhow::Error::from)
                .and_then(|r| r)
                .and_then(results);
            _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.status = match response {
                    Ok(hits) => {
                        this.hits = hits;
                        match this.hits.len() {
                            0 => format!("No results for “{query}”"),
                            1 => format!("1 result for “{query}”"),
                            n => format!("{n} results for “{query}”"),
                        }
                    }
                    Err(e) => format!("Search failed: {e:#}"),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn add(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.hits.get_mut(index) else {
            return;
        };
        if hit.queued {
            return;
        }
        let s = self.engine.settings();
        match self.engine.enqueue(
            AddTorrent::from_url(hit.url.clone()),
            hit.title.clone(),
            None,
            !s.start_added,
            s.add_window,
            None,
        ) {
            Ok(()) => hit.queued = true,
            Err(e) => self.status = format!("Couldn’t add torrent: {e:#}"),
        }
        cx.notify();
    }
}

impl Render for Search {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::of(window, cx);
        let rows = self.hits.iter().enumerate().map(|(i, hit)| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .p_2()
                .border_b_1()
                .border_color(t.border)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(div().truncate().child(hit.title.clone()))
                        .child(
                            div()
                                .truncate()
                                .text_color(t.muted)
                                .text_size(px(11.))
                                .child(hit.detail.clone()),
                        ),
                )
                .when(hit.queued, |el| {
                    el.child(div().text_color(t.muted).child("Queued"))
                })
                .when(!hit.queued, |el| {
                    el.child(
                        button(("add", i), "Add", &t, false)
                            .on_click(cx.listener(move |this, _, _, cx| this.add(i, cx))),
                    )
                })
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg)
            .font_family(t.font.clone())
            .text_color(t.text)
            .text_size(px(12.))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "enter" => this.submit(cx),
                    "escape" => window.remove_window(),
                    _ => {}
                }
            }))
            .child(drag_region(px(44.)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .px_5()
                    .pb_4()
                    .child(
                        div()
                            .text_size(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.command.title.trim_end_matches('…').to_owned()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(30.))
                                    .px_2()
                                    .bg(t.surface)
                                    .rounded(t.r_md())
                                    .border_1()
                                    .border_color(t.border)
                                    .child(self.query.clone()),
                            )
                            .child(
                                button(
                                    "search",
                                    if self.busy { "Searching…" } else { "Search" },
                                    &t,
                                    !self.busy,
                                )
                                .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                            ),
                    )
                    .child(div().text_color(t.muted).child(self.status.clone()))
                    .child(
                        div()
                            .id("results")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .children(rows),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_only_accepts_transfer_links() {
        let hit = |url: &str| results(json!([{"title":"Example", "url":url}]));
        assert!(hit("https://archive.org/download/example/example_archive.torrent").is_ok());
        assert!(hit("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567").is_ok());
        assert!(hit("file:///tmp/test.torrent").is_err());
        assert!(hit("torrie://install?url=https://example.org").is_err());
        assert!(hit("magnet:?dn=example").is_err());
        assert!(hit("magnet:?xt=urn:btih:bad").is_err());
        assert!(results(json!([])).unwrap().is_empty());
    }
}
