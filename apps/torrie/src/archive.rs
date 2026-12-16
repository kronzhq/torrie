//! Archive.org Search runs in plugin mode, before the UI or torrent engine starts.
use std::{
    io::{self, BufRead, Write},
    process::Command,
};

use anyhow::{Context as _, ensure};
use serde_json::{Value, json};
use url::Url;

fn endpoint(query: &str) -> anyhow::Result<Url> {
    let mut terms: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .map(|word| format!(r#"title:"{word}""#))
        .collect();
    ensure!(
        !terms.is_empty(),
        "Enter a title containing letters or numbers"
    );
    terms.push(r#"format:"Archive BitTorrent""#.into());
    terms.push("-access-restricted-item:true".into());
    let mut url = Url::parse("https://archive.org/advancedsearch.php")?;
    url.query_pairs_mut()
        .append_pair("q", &terms.join(" AND "))
        .append_pair("fl[]", "identifier")
        .append_pair("fl[]", "title")
        .append_pair("fl[]", "mediatype")
        .append_pair("fl[]", "year")
        .append_pair("sort[]", "downloads desc")
        .append_pair("rows", "50")
        .append_pair("output", "json");
    Ok(url)
}

fn hits(data: &Value) -> anyhow::Result<Value> {
    let docs = data["response"]["docs"]
        .as_array()
        .context("Invalid search response")?;
    let rows = docs
        .iter()
        .take(50)
        .filter_map(|doc| {
            let key = doc["identifier"].as_str()?;
            if key.is_empty()
                || key.len() > 200
                || key.starts_with('.')
                || !key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            {
                return None;
            }
            let title = doc["title"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(key);
            let mut parts = vec!["Internet Archive".to_string()];
            for field in ["mediatype", "year"] {
                match &doc[field] {
                    Value::String(s) if !s.is_empty() => parts.push(s.clone()),
                    Value::Number(n) => parts.push(n.to_string()),
                    _ => {}
                }
            }
            parts.push(key.to_owned());
            Some(json!({
                "title": title.chars().take(300).collect::<String>(),
                "detail": parts.join(" · ").chars().take(350).collect::<String>(),
                "url": format!("https://archive.org/download/{key}/{key}_archive.torrent")
            }))
        })
        .collect();
    Ok(Value::Array(rows))
}

fn search(query: &str) -> anyhow::Result<Value> {
    let output = Command::new("/usr/bin/curl")
        .args([
            "-qfsS",
            "--max-time",
            "18",
            "--max-filesize",
            "1048576",
            "-A",
            "Torrie-Search/1.0",
        ])
        .arg(endpoint(query)?.as_str())
        .output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    hits(&serde_json::from_slice(&output.stdout)?)
}

pub fn run() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let msg: Value = serde_json::from_str(&line?)?;
        let (Some(id), Some(method)) = (msg.get("id"), msg["method"].as_str()) else {
            continue;
        };
        let result = match method {
            "search.query" => search(msg["params"]["query"].as_str().unwrap_or_default())
                .map_err(|e| (-32000, format!("Internet Archive: {e:#}"))),
            _ => Err((-32601, "Unknown method".into())),
        };
        writeln!(stdout, "{}", crate::rpc::response(id.clone(), result))?;
        stdout.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_terms_are_quoted_and_torrents_required() {
        assert!(endpoint("!").is_err());
        let url = endpoint("Bunny & café").unwrap();
        assert_eq!(
            url.query_pairs().next().unwrap().1,
            r#"title:"Bunny" AND title:"café" AND format:"Archive BitTorrent" AND -access-restricted-item:true"#
        );
    }

    #[test]
    fn archive_links_are_built_from_valid_identifiers() {
        let result = hits(&json!({"response":{"docs":[{"identifier":"../bad"},{"identifier":"abc","year":2008}]}})).unwrap();
        assert_eq!(
            result,
            json!([{"title":"abc","detail":"Internet Archive · 2008 · abc","url":"https://archive.org/download/abc/abc_archive.torrent"}])
        );
        assert!(hits(&json!({"error":"failed"})).is_err());
    }
}
