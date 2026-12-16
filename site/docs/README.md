# Getting started

Download [Torrie.dmg](https://dl.kronz.xyz/torrie/Torrie.dmg), drag Torrie to Applications and launch it once. It then opens `.torrent` files and `magnet:` links. Torrie needs macOS 12 or later.

| | |
|---|---|
| Settings file | `~/Library/Application Support/Torrie/settings.json`, readable by you only |
| Plugins folder | `~/Library/Application Support/Torrie/plugins/` |
| Add a torrent | Drag in a `.torrent`, click a `magnet:` link, or paste one with `Cmd+U` |
| Inspector | `Cmd+I`: overview, files, peers and trackers |

- [Remote control](remote-control.md): the web remote, Torrie's API and the Transmission protocol.
- [Plugins](plugins.md): hooks, plugin processes, packages and recipes.

<!-- These files are also the website's docs page: after editing, run `uv run site/build.py` to rebuild site/docs.html. -->

## RSS feeds

Open **Settings → RSS → Add Feed** and enter an HTTP or HTTPS URL for an RSS or Atom feed. Repeat for each subscription. Use **Edit** to change a URL or its rules, or **×** to remove a subscription.

Choose **Add Rule** to filter titles. Each rule matches all its words in any order, ignoring case. For example, separate rules for `nature 1080p` and `history 720p` accept either combination. An item that matches both downloads once. With no rules, Torrie adds every new item.

Torrie skips the backlog on the first successful check of a URL, then checks every 15 minutes while running. The RSS tab shows the latest check for each feed.
