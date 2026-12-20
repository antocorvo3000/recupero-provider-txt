use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, io::Read, path::Path, process::Command};
use url::Url;

const MAX_SOURCE_BYTES: u64 = 512 * 1024;
const KOTLIN_PLAYLIST: &str = r#"(?m)^[ \t]*(?:(?:val|var) (?:iptvUrl|playlistUrl)\s*=\s*|val data\s*=\s*IptvPlaylistParser\(\)\.parseM3U\(app\.get\()"(https?://[^"\s$]+\.m3u8?)""#;
const KOTLIN_DECLARATION: &str = r#"(?m)^\s*(?:(?:private|protected|internal|final|override|const)\s+)*(?:val|var)\s+(?:mainUrl|DEFAULT_(?:BASE|SITE)_URL)\s*(?::\s*String\s*)?=\s*"(https?://[^"\s$]+)""#;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Txt { url: String },
    Github { format: Format },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Stream4me,
    Streamvix,
    Cloudstream,
    Streamload,
    Downloader,
    StreamingcommunityApi,
    Torrentio,
    Corsaronero,
}

pub type Logos = BTreeMap<String, String>;

impl Kind {
    pub fn read(&self, id: &str, client: &Client) -> Result<(Vec<String>, Logos)> {
        match self {
            Self::Txt { url } => {
                let mut bytes = Vec::new();
                client
                    .get(url)
                    .send()?
                    .error_for_status()?
                    .take(MAX_SOURCE_BYTES + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() as u64 <= MAX_SOURCE_BYTES, "feed troppo grande");
                let text = std::str::from_utf8(&bytes)?.trim_start_matches('\u{feff}');
                Ok((text.lines().map(str::to_owned).collect(), Logos::new()))
            }
            Self::Github { format } => {
                ensure!(
                    id.split_once('/').is_some_and(|(owner, repo)| {
                        [owner, repo].iter().all(|part| {
                            !part.is_empty()
                                && part.bytes().all(|byte| {
                                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                                })
                        })
                    }),
                    "identificativo GitHub non valido"
                );
                let dir = tempfile::tempdir()?;
                let root = dir.path();
                git(root, &["init", "--bare", "--quiet"])?;
                let remote = format!("https://github.com/{id}.git");
                git(
                    root,
                    &[
                        "fetch",
                        "--quiet",
                        "--depth=1",
                        "--no-tags",
                        "--no-recurse-submodules",
                        &remote,
                        "HEAD",
                    ],
                )?;
                let addresses = format.read(root)?;
                let logos = match format {
                    Format::Stream4me => stream4me_logos(root).unwrap_or_default(),
                    Format::Cloudstream => cloudstream_logos(root).unwrap_or_default(),
                    _ => Logos::new(),
                };
                Ok((addresses, logos))
            }
        }
    }
}

fn cloudstream_logos(root: &Path) -> Result<Logos> {
    let declarations = git(
        root,
        &[
            "grep",
            "-I",
            "-n",
            "-E",
            "(mainUrl|DEFAULT_(BASE|SITE)_URL).*https?://",
            "FETCH_HEAD",
            "--",
            "*.kt",
            ":(exclude,icase,glob)**/extractors/**",
            ":(exclude,icase,glob)**/*extractor*.kt",
            ":(exclude,icase,glob)**/test/**",
        ],
    )?;
    let icon_lines = git(
        root,
        &[
            "grep",
            "-I",
            "-n",
            "-E",
            "iconUrl[[:blank:]]*=",
            "FETCH_HEAD",
            "--",
            "*.gradle.kts",
        ],
    )?;
    let key = |line: &str| {
        let line = line.strip_prefix("FETCH_HEAD:")?;
        let mut parts = line.splitn(3, ':');
        let project = parts.next()?.split_once('/')?.0.to_owned();
        parts.next()?;
        Some((project, parts.next()?.to_owned()))
    };
    let icon_pattern = Regex::new(r#"^\s*iconUrl\s*=\s*"(https://[^"\s$]+)""#)?;
    let published: Logos = icon_lines
        .lines()
        .filter_map(key)
        .filter_map(|(project, line)| {
            let icon = icon_pattern
                .captures(&line)?
                .get(1)?
                .as_str()
                .replace("%size%", "128");
            let parsed = Url::parse(&icon).ok()?;
            (parsed.scheme() == "https"
                && parsed.domain().is_some()
                && parsed.username().is_empty()
                && parsed.password().is_none())
            .then_some((project, icon))
        })
        .collect();
    let mut logos = Logos::new();
    for (project, line) in declarations.lines().filter_map(key) {
        let Some(icon) = published.get(&project) else {
            continue;
        };
        for value in captures(KOTLIN_DECLARATION, &line) {
            if let Some(host) = Url::parse(&value)
                .ok()
                .and_then(|url| url.domain().map(str::to_owned))
            {
                logos.entry(host).or_insert_with(|| icon.clone());
            }
        }
    }
    Ok(logos)
}

fn stream4me_logos(root: &Path) -> Result<Logos> {
    let data = json(root, "channels.json")?;
    let mut logos = Logos::new();
    for group in ["direct", "findhost"] {
        let Some(channels) = data[group].as_object() else {
            continue;
        };
        for (id, value) in channels {
            if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                continue;
            }
            let Ok(profile) = json(root, &format!("channels/{id}.json")) else {
                continue;
            };
            let Some(icon) = profile["thumbnail"].as_str().and_then(stream4me_thumbnail) else {
                continue;
            };
            logos.insert(format!("profile:{id}"), icon.clone());
            if let Some(host) = value
                .as_str()
                .and_then(|value| Url::parse(value).ok())
                .and_then(|url| url.domain().map(str::to_owned))
            {
                logos.insert(host, icon);
            }
        }
    }
    let paths = git(
        root,
        &["ls-tree", "-r", "--name-only", "FETCH_HEAD", "servers"],
    )?;
    for path in paths
        .lines()
        .filter(|path| path.starts_with("servers/") && path.ends_with(".json"))
    {
        let Some(id) = path
            .strip_prefix("servers/")
            .and_then(|path| path.strip_suffix(".json"))
        else {
            continue;
        };
        if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            continue;
        }
        if let Ok(profile) = json(root, path) {
            if let Some(icon) = profile["thumbnail"].as_str().and_then(stream4me_thumbnail) {
                logos.insert(format!("resolver:{id}"), icon);
            }
        }
    }
    for (id, value) in stream4me_torrent_channels(root) {
        let Ok(profile) = json(root, &format!("channels/{id}.json")) else {
            continue;
        };
        let Some(icon) = profile["thumbnail"].as_str().and_then(stream4me_thumbnail) else {
            continue;
        };
        if let Some(host) = Url::parse(&value)
            .ok()
            .and_then(|url| url.domain().map(str::to_owned))
        {
            logos.insert(host, icon);
        }
    }
    Ok(logos)
}

fn stream4me_torrent_channels(root: &Path) -> Vec<(&'static str, String)> {
    [
        ("1337x", r#"(?m)^host\s*=\s*['"](https?://[a-zA-Z0-9.-]+)"#),
        (
            "thepiratebay",
            r#"(?m)^\s*api_url\s*=\s*['"](https?://[a-zA-Z0-9.-]+)/"#,
        ),
    ]
    .into_iter()
    .flat_map(|(id, pattern)| {
        captures(
            pattern,
            &file(root, &format!("channels/{id}.py")).unwrap_or_default(),
        )
        .into_iter()
        .map(move |url| (id, url))
    })
    .collect()
}

fn stream4me_thumbnail(value: &str) -> Option<String> {
    if let Ok(url) = Url::parse(value) {
        return (url.scheme() == "https"
            && url.domain().is_some()
            && url.username().is_empty()
            && url.password().is_none())
        .then(|| url.into());
    }
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    Some(format!(
        "https://raw.githubusercontent.com/Stream4me/media/master/resources/thumb/{value}"
    ))
}

impl Format {
    fn read(&self, root: &Path) -> Result<Vec<String>> {
        match self {
            Self::Stream4me => {
                let data = json(root, "channels.json")?;
                let mut urls = Vec::new();
                for section in ["direct", "findhost"] {
                    urls.extend(mapping(&data[section], |_| true)?);
                }
                urls.extend(
                    stream4me_torrent_channels(root)
                        .into_iter()
                        .map(|(_, url)| url),
                );
                Ok(urls
                    .into_iter()
                    .filter(|url| !url.starts_with("https://www.domainname.de/"))
                    .collect())
            }
            Self::Streamvix => {
                let mut urls = Vec::new();
                let mut errors = Vec::new();
                for path in ["config/domains.json", "config/provider_urls.json"] {
                    match json(root, path)
                        .and_then(|data| mapping(&data, |key| key != "mapping_api"))
                    {
                        Ok(values) => urls.extend(values.iter().filter_map(|value| website(value))),
                        Err(error) => errors.push(error.to_string()),
                    }
                }
                ensure!(errors.is_empty(), "{}", errors.join(", "));
                Ok(urls)
            }
            Self::Cloudstream => {
                let text = git(
                    root,
                    &[
                        "grep",
                        "-I",
                        "-h",
                        "-E",
                        "((mainUrl|DEFAULT_(BASE|SITE)_URL).*https?://|https?://.*\\.m3u8?)",
                        "FETCH_HEAD",
                        "--",
                        "*.kt",
                        ":(exclude,icase,glob)**/extractors/**",
                        ":(exclude,icase,glob)**/*extractor*.kt",
                        ":(exclude,icase,glob)**/test/**",
                    ],
                )?;
                let mut urls = captures(KOTLIN_DECLARATION, &text);
                urls.extend(captures(KOTLIN_PLAYLIST, &text));
                Ok(urls)
            }
            Self::Streamload => {
                let data = json(root, "domains.json")?;
                let services = data["services"].as_object().context("servizi assenti")?;
                let mut urls = Vec::new();
                for service in services.values() {
                    let primary = service["primary"].as_str().into_iter();
                    let fallbacks = service["fallbacks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str);
                    urls.extend(primary.chain(fallbacks).filter_map(website));
                }
                Ok(urls)
            }
            Self::Downloader => {
                let text = file(root, "app/config.py")?;
                Ok(
                    captures(r#"(?m)^ANIMEUNITY_DEFAULT_HOST\s*=\s*"([^"]+)""#, &text)
                        .iter()
                        .filter_map(|value| website(value))
                        .collect(),
                )
            }
            Self::StreamingcommunityApi => {
                let data = json(root, "data.json")?;
                let suffix = data["domain"].as_str().context("dominio assente")?;
                let tail = Regex::new(r"^[a-zA-Z]{2,63}$").unwrap();
                ensure!(tail.is_match(suffix), "suffisso sorgente non valido");
                Ok(vec![format!("https://streamingcommunity.{suffix}/")])
            }
            Self::Torrentio => {
                let text = file(root, "addon/crates/addon/src/http/manifest.rs")?;
                Ok(captures(r"visit (https://[a-zA-Z0-9.-]+)", &text)
                    .into_iter()
                    .map(|url| format!("{url}/manifest.json"))
                    .collect())
            }
            Self::Corsaronero => {
                let text = file(root, "addon.js")?;
                Ok(captures(r"(https?://[a-zA-Z0-9.-]+)/torrent-ita/", &text))
            }
        }
    }
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=25",
        ])
        .args(args)
        .output()
        .context("impossibile avviare Git")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail = detail.lines().next().unwrap_or("nessuna corrispondenza");
        bail!("git {}: {detail}", args[0]);
    }
    ensure!(
        output.stdout.len() as u64 <= MAX_SOURCE_BYTES,
        "metadati troppo grandi"
    );
    String::from_utf8(output.stdout).context("metadati non UTF-8")
}

fn file(root: &Path, path: &str) -> Result<String> {
    git(root, &["show", &format!("FETCH_HEAD:{path}")])
}

fn json(root: &Path, path: &str) -> Result<Value> {
    serde_json::from_str(&file(root, path)?).with_context(|| format!("JSON non valido in {path}"))
}

fn mapping(value: &Value, include: impl Fn(&str) -> bool) -> Result<Vec<String>> {
    let entries = value.as_object().context("mappa provider assente")?;
    Ok(entries
        .iter()
        .filter(|(key, _)| include(key))
        .flat_map(|(_, value)| match value {
            Value::String(url) => vec![url.clone()],
            Value::Array(values) => values
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            _ => Vec::new(),
        })
        .collect())
}

fn captures(pattern: &str, text: &str) -> Vec<String> {
    Regex::new(pattern)
        .expect("Pattern interno non valido")
        .captures_iter(text)
        .map(|m| m[1].to_owned())
        .collect()
}

fn website(value: &str) -> Option<String> {
    if value.starts_with("https://") || value.starts_with("http://") {
        return Some(value.to_owned());
    }
    let bare = Regex::new(r"^[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)+$").unwrap();
    bare.is_match(value).then(|| format!("https://{value}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_declarations_without_comments_templates_or_request_urls() {
        let text = r#"
    override var mainUrl = "https://archive.org"
    private const val DEFAULT_SITE_URL: String = "https://www.arte.tv"
    // override var mainUrl = "https://example.com"
    override var mainUrl = "https://$host/"
    val api = "https://api.example.com"
"#;
        assert_eq!(
            captures(KOTLIN_DECLARATION, text),
            ["https://archive.org", "https://www.arte.tv"]
        );
    }
}
