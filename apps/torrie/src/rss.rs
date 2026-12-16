//! RSS auto-download: every 15 minutes, adds new items of each feed in Settings whose title matches its filter.
//! A feed's first read only marks what's there as seen, so adding a feed doesn't grab its whole backlog.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use librqbit::AddTorrent;
use serde::{Deserialize, Serialize};

use crate::engine::{Engine, config_dir};

const EVERY: Duration = Duration::from_secs(15 * 60);
/// Item ids remembered per feed; feeds list far fewer.
const REMEMBER: usize = 1000;

#[derive(Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Feed {
    pub url: String,
    /// Words every title must contain, in any case; empty takes every item.
    pub filter: String,
    /// Keep the original first rule compatible with existing settings and RPC clients.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_rules: Vec<String>,
}

impl Feed {
    pub fn rules(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.filter)
            .chain(&self.additional_rules)
            .map(String::as_str)
            .filter(|rule| !rule.trim().is_empty())
    }
}

#[derive(Default)]
pub struct Monitor {
    pub changed: tokio::sync::Notify,
    checks: Mutex<BTreeMap<String, Check>>,
}

enum Check {
    Checking,
    Finished(Instant, &'static str),
}

impl Monitor {
    fn record(&self, url: &str, check: Check) {
        self.checks.lock().unwrap().insert(url.to_owned(), check);
    }

    pub fn status(&self, url: &str) -> String {
        match self.checks.lock().unwrap().get(url) {
            None => "Waiting for first check".into(),
            Some(Check::Checking) => "Checking…".into(),
            Some(Check::Finished(at, state)) => {
                let minutes = at.elapsed().as_secs() / 60;
                if minutes == 0 {
                    format!("{state} · Checked just now")
                } else {
                    format!("{state} · Checked {minutes} min ago")
                }
            }
        }
    }
}

#[derive(Debug, PartialEq)]
struct Item {
    /// The guid, else the link.
    id: String,
    title: String,
    /// A .torrent URL or magnet link.
    link: String,
}

/// Item ids seen so far, by feed URL. A feed missing here hasn't been read yet.
type Seen = BTreeMap<String, Vec<String>>;

fn seen_path() -> PathBuf {
    config_dir().join("rss.json")
}

/// Polls the feeds for as long as Torrie runs.
pub async fn watch(engine: Arc<Engine>) {
    let mut seen: Seen = match crate::engine::read_state(&seen_path()) {
        Ok(v) => v,
        Err(e) => {
            engine.report(format!("RSS: {e:#}"));
            return;
        }
    };
    let mut every = tokio::time::interval(EVERY);
    loop {
        let scheduled = tokio::select! {
            _ = every.tick() => true,
            _ = engine.rss.changed.notified() => false,
        };
        let s = engine.settings();
        engine
            .rss
            .checks
            .lock()
            .unwrap()
            .retain(|url, _| s.rss_feeds.iter().any(|f| f.url == *url));
        let mut changed = false;
        for feed in &s.rss_feeds {
            if !scheduled && engine.rss.checks.lock().unwrap().contains_key(&feed.url) {
                continue;
            }
            engine.rss.record(&feed.url, Check::Checking);
            let result = fetch(&feed.url).await;
            // A subscription may have been edited or removed during the request.
            let current = engine.settings();
            let Some(feed) = current.rss_feeds.iter().find(|f| f.url == feed.url) else {
                continue;
            };
            let items = match result {
                Ok(items) => items,
                Err(e) => {
                    engine
                        .rss
                        .record(&feed.url, Check::Finished(Instant::now(), "Check failed"));
                    engine.report(format!("RSS feed {}: {e:#}", feed.url));
                    continue;
                }
            };
            let mut state = "Active";
            for link in pick(&mut seen, feed, &items) {
                if let Err(e) = engine.enqueue(
                    AddTorrent::from_url(link.link),
                    link.title,
                    None,
                    !current.start_added,
                    false,
                    None,
                ) {
                    state = "Download failed";
                    seen.get_mut(&feed.url).unwrap().retain(|id| id != &link.id);
                    engine.report(format!("RSS: {e:#}"));
                }
            }
            engine
                .rss
                .record(&feed.url, Check::Finished(Instant::now(), state));
            changed = true;
        }
        // Forget feeds that were removed.
        let before = seen.len();
        seen.retain(|url, _| s.rss_feeds.iter().any(|f| f.url == *url));
        if changed || seen.len() != before {
            let res = serde_json::to_vec(&seen)
                .map_err(Into::into)
                .and_then(|b| crate::engine::write_atomic(&seen_path(), &b, true));
            if let Err(e) = res {
                engine.report(format!("Saving RSS state: {e}"));
            }
        }
    }
}

/// Marks `items` seen; returns the new ones to add. On a feed's first read, none.
fn pick(seen: &mut Seen, feed: &Feed, items: &[Item]) -> Vec<Item> {
    let first = !seen.contains_key(&feed.url);
    let ids = seen.entry(feed.url.clone()).or_default();
    let mut known: HashSet<String> = ids.iter().cloned().collect();
    let current: HashSet<_> = items.iter().map(|i| i.id.as_str()).collect();
    ids.retain(|id| !current.contains(id.as_str()));
    let rules: Vec<Vec<String>> = feed
        .rules()
        .map(|rule| rule.split_whitespace().map(str::to_lowercase).collect())
        .collect();
    let mut new = vec![];
    let mut present = HashSet::new();
    for it in items {
        if present.insert(&it.id) {
            ids.push(it.id.clone());
        }
        if !known.insert(it.id.clone()) {
            continue;
        }
        let title = it.title.to_lowercase();
        if !first
            && (rules.is_empty()
                || rules
                    .iter()
                    .any(|words| words.iter().all(|w| title.contains(w))))
        {
            new.push(Item {
                id: it.id.clone(),
                title: it.title.clone(),
                link: it.link.clone(),
            });
        }
    }
    let over = ids.len().saturating_sub(REMEMBER.max(current.len()));
    ids.drain(..over);
    new
}

async fn fetch(url: &str) -> anyhow::Result<Vec<Item>> {
    let out = tokio::process::Command::new("/usr/bin/curl")
        .args(["-fsSL", "--proto", "=http,https", "--max-time", "60", url])
        .output()
        .await
        .context("curl")?;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    parse(&String::from_utf8_lossy(&out.stdout))
}

/// RSS `<item>`s and Atom `<entry>`s with a torrent link: an enclosure, a `magnetURI`, or the item's link.
fn parse(xml: &str) -> anyhow::Result<Vec<Item>> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(xml, opts).context("not an RSS feed")?;
    anyhow::ensure!(
        matches!(doc.root_element().tag_name().name(), "rss" | "feed" | "RDF"),
        "Expected RSS or Atom"
    );
    let items = doc
        .descendants()
        .filter(|n| matches!(n.tag_name().name(), "item" | "entry"))
        .filter_map(|n| {
            let child = |name: &str| n.children().find(|c| c.tag_name().name() == name);
            let text = |name: &str| {
                child(name)
                    .and_then(|c| c.text())
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned)
            };
            let link = (child("enclosure")
                .and_then(|c| c.attribute("url"))
                .map(str::to_owned))
            .or_else(|| text("magnetURI"))
            .or_else(|| text("link"))
            .or_else(|| {
                child("link")
                    .and_then(|c| c.attribute("href"))
                    .map(str::to_owned)
            })?;
            Some(Item {
                id: text("guid")
                    .or_else(|| text("id"))
                    .unwrap_or_else(|| link.clone()),
                title: text("title").unwrap_or_default(),
                link,
            })
        })
        .collect();
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &str = r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torrent="http://xmlns.ezrss.it/0.1/"><channel><title>t</title>
  <item><title>Show S01E01 1080p</title><guid>g1</guid>
    <enclosure url="https://x.org/1.torrent" type="application/x-bittorrent"/></item>
  <item><title>Show S01E01 720p</title><link>https://x.org/2.torrent</link></item>
  <item><title>Other</title><torrent:magnetURI>magnet:?xt=urn:btih:abc</torrent:magnetURI></item>
  <item><title>No link</title></item>
</channel></rss>"#;

    #[test]
    fn parses_rss_and_atom() {
        let items = parse(RSS).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0],
            Item {
                id: "g1".into(),
                title: "Show S01E01 1080p".into(),
                link: "https://x.org/1.torrent".into()
            }
        );
        assert_eq!(items[1].id, "https://x.org/2.torrent");
        assert_eq!(items[2].link, "magnet:?xt=urn:btih:abc");
        let atom = r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>A</title><id>e1</id>
            <link href="https://x.org/a.torrent"/></entry></feed>"#;
        assert_eq!(parse(atom).unwrap()[0].link, "https://x.org/a.torrent");
        assert!(parse("not xml").is_err());
        assert!(parse("<html/>").is_err());
    }

    #[test]
    fn picks_new_matching_items_after_the_first_read() {
        let feed = Feed {
            url: "u".into(),
            filter: "show 1080P".into(),
            ..Default::default()
        };
        let mut seen = Seen::new();
        let items = parse(RSS).unwrap();
        assert!(pick(&mut seen, &feed, &items[..1]).is_empty(), "first read");
        let got = pick(&mut seen, &feed, &items);
        assert!(got.is_empty(), "720p and Other don't match");
        let mut next = parse(RSS).unwrap();
        next[0].id = "g2".into();
        let got = pick(&mut seen, &feed, &next);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].link, "https://x.org/1.torrent");
        assert!(pick(&mut seen, &feed, &next).is_empty(), "only once");
    }

    #[test]
    fn subscriptions_keep_separate_history_and_match_any_rule_once() {
        let legacy = r#"{"url":"https://example.org/a","filter":"SHOW 1080p"}"#;
        let mut a: Feed = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&a).unwrap(), legacy);
        a.additional_rules = vec!["1080P".into(), "other".into(), " ".into()];
        let a: Feed = serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        let b = Feed {
            url: "https://example.org/b".into(),
            filter: "720p show".into(),
            ..Default::default()
        };
        let mut seen = Seen::new();
        let items = parse(RSS).unwrap();
        pick(&mut seen, &a, &[]);
        pick(&mut seen, &b, &[]);
        let matches = pick(&mut seen, &a, &items);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0], items[0]);
        assert_eq!(matches[1], items[2]);
        assert_eq!(pick(&mut seen, &b, &items), items[1..2]);
        assert!(pick(&mut seen, &a, &items).is_empty());
    }

    #[test]
    fn duplicate_and_large_feeds_are_idempotent() {
        let feed = Feed::default();
        let mut seen = Seen::new();
        pick(&mut seen, &feed, &[]);
        let mut items: Vec<_> = (0..=REMEMBER)
            .map(|n| Item {
                id: n.to_string(),
                title: String::new(),
                link: String::new(),
            })
            .collect();
        items.push(Item {
            id: "0".into(),
            title: String::new(),
            link: String::new(),
        });
        assert_eq!(pick(&mut seen, &feed, &items).len(), REMEMBER + 1);
        items.reverse();
        assert!(pick(&mut seen, &feed, &items).is_empty());
        assert_eq!(seen[""].len(), REMEMBER + 1);
    }
}
