use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::{BTreeMap, BTreeSet}, io::Read, path::Path, process::Command};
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
    Corsaroviola,
    DramaJavascript,
    DramaKotlin,
    DramaEpisodeIndex,
    DramaTmdbJson,
    DramaCatalogApi,
    DramaEmbedApi,
}

pub type Logos = BTreeMap<String, String>;

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct Profiles {
    pub providers: BTreeMap<String, String>,
    pub video: BTreeMap<String, String>,
    #[serde(default)]
    pub video_mirrors: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub candidates: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub catalog: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub revisions: BTreeMap<String, String>,
    /// Regole profilo→adattatore dichiarate dai repository sorgente. Non fa parte del
    /// sidecar dei profili: viaggia solo nel documento delle regole.
    #[serde(skip)]
    pub drivers: BTreeMap<String, serde_json::Value>,
    /// Relè esterni dichiarati a mano: come gli adattatori, viaggiano solo
    /// nel documento delle regole del motore.
    #[serde(skip)]
    pub relays: Vec<String>,
}

impl Profiles {
    pub fn merge(&mut self, other: Self) {
        for (domain, profile) in other.providers {
            self.providers.entry(domain).or_insert(profile);
        }
        for (domain, resolver) in other.video {
            self.video.entry(domain).or_insert(resolver);
        }
        for (resolver, hosts) in other.video_mirrors {
            let known = self.video_mirrors.entry(resolver).or_default();
            for host in hosts {
                if !known.contains(&host) {
                    known.push(host);
                }
            }
        }
        for (domain, profiles) in other.candidates {
            let known = self.candidates.entry(domain).or_default();
            for profile in profiles {
                if !known.contains(&profile) {
                    known.push(profile);
                }
            }
        }
        for (source, revision) in other.revisions {
            self.revisions.entry(source).or_insert(revision);
        }
        for (profile, markers) in other.catalog {
            let known = self.catalog.entry(profile).or_default();
            for marker in markers {
                if !known.contains(&marker) {
                    known.push(marker);
                }
            }
        }
        for (profile, driver) in other.drivers {
            self.drivers.entry(profile).or_insert(driver);
        }
    }

    fn provider(&mut self, value: &str, profile: &str) {
        let domain = website(value)
            .and_then(|url| Url::parse(&url).ok())
            .and_then(|url| url.domain().map(str::to_owned));
        if let Some(domain) = domain {
            let domain = domain.trim_start_matches("www.").to_owned();
            self.providers
                .entry(domain.clone())
                .or_insert_with(|| profile.to_owned());
            let alternatives = self.candidates.entry(domain).or_default();
            if !alternatives.iter().any(|known| known == profile) {
                alternatives.push(profile.to_owned());
            }
        }
    }
}

impl Kind {
    pub fn read(&self, id: &str, client: &Client) -> Result<(Vec<String>, Logos, Profiles)> {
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
                Ok((
                    text.lines().map(str::to_owned).collect(),
                    Logos::new(),
                    Profiles::default(),
                ))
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
                let mut profiles = source_profiles(format, root, &addresses)?;
                if let Some(pack) = rule_pack(root)? {
                    pack.apply(&addresses, &mut profiles)?;
                }
                profiles.revisions.insert(
                    id.to_owned(),
                    git(root, &["rev-parse", "FETCH_HEAD"])?.trim().to_owned(),
                );
                Ok((addresses, logos, profiles))
            }
        }
    }
}

fn rule_pack(root: &Path) -> Result<Option<RulePack>> {
    const FILE: &str = "provider-rules.json";
    let entry = git(root, &["ls-tree", "FETCH_HEAD", "--", FILE])?;
    if entry.is_empty() {
        return Ok(None);
    }
    ensure!(entry.starts_with("100644 blob "), "Il file di regole deve essere un documento JSON");
    serde_json::from_str(&file(root, FILE)?).map(Some).context("File di regole non valido")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulePack {
    version: u8,
    #[serde(default)]
    providers: BTreeMap<String, String>,
    #[serde(default)]
    video: BTreeMap<String, String>,
    #[serde(default)]
    candidates: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    video_mirrors: BTreeMap<String, Vec<String>>,
    /// Profilo→adattatore dichiarati esplicitamente dal repository sorgente.
    #[serde(default)]
    drivers: Vec<DriverRule>,
}

/// Una regola profilo→adattatore: il profilo è un nome noto, il driver è il JSON
/// dell'adattatore che il motore dell'applicazione consumerà.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DriverRule {
    profile: String,
    driver: serde_json::Value,
}

impl RulePack {
    fn apply(self, addresses: &[String], profiles: &mut Profiles) -> Result<()> {
        ensure!(self.version == 1, "Versione delle regole non supportata");
        ensure!(
            self.providers.len() + self.video.len() + self.candidates.len() <= crate::MAX_URLS
                && self.video_mirrors.len() <= 40
                && self.drivers.len() <= 200,
            "Troppe regole nella fonte"
        );
        let known_hosts = crate::hosts(
            &addresses.iter().filter_map(|value| crate::address(value)).collect(),
        );
        let known_profiles: BTreeSet<_> = profiles.providers.values().cloned()
            .chain(profiles.candidates.values().flatten().cloned()).collect();
        let known_resolvers: BTreeSet<_> = profiles.video.values().cloned().collect();
        let domain = |host: &str| {
            let url = format!("https://{host}/");
            crate::address(&url).as_deref() == Some(url.as_str())
                && Url::parse(&url).ok().is_some_and(|url| url.domain() == Some(host))
        };
        // Validate the entire document before applying any of its changes.
        ensure!(self.providers.iter().all(|(host, profile)| {
            domain(host) && known_hosts.contains(host) && known_profiles.contains(profile)
        }), "Il file contiene domini o adattatori non dichiarati per il catalogo");
        ensure!(self.video.iter().all(|(host, resolver)| {
            domain(host) && known_resolvers.contains(resolver)
                && profiles.video.get(host).is_none_or(|current| current == resolver)
        }), "Il file contiene un resolver sconosciuto o incompatibile");
        ensure!(self.candidates.iter().all(|(host, candidates)| {
            domain(host) && known_hosts.contains(host)
                && (1..=8).contains(&candidates.len())
                && candidates.iter().all(|profile| known_profiles.contains(profile))
        }), "Il file contiene adattatori alternativi non validi");
        ensure!(self.video_mirrors.iter().all(|(resolver, hosts)| {
            known_resolvers.contains(resolver)
                && (1..=4).contains(&hosts.len())
                && hosts.iter().all(|host| {
                    let mapped = self.video.get(host).or_else(|| profiles.video.get(host));
                    domain(host) && mapped == Some(resolver)
                })
        }), "Il file contiene destinazioni video incompatibili");
        ensure!(self.drivers.iter().all(|rule| known_profiles.contains(&rule.profile)),
            "Il file contiene un profilo sconosciuto");
        for (host, mut candidates) in self.candidates {
            let mut seen = BTreeSet::new();
            candidates.retain(|candidate| seen.insert(candidate.clone()));
            profiles.candidates.insert(host, candidates);
        }
        for (host, profile) in self.providers {
            let candidates = profiles.candidates.entry(host.clone()).or_default();
            candidates.retain(|candidate| candidate != &profile);
            candidates.insert(0, profile.clone());
            profiles.providers.insert(host, profile);
        }
        profiles.video.extend(self.video);
        for (resolver, mut hosts) in self.video_mirrors {
            let mut seen = BTreeSet::new();
            hosts.retain(|host| seen.insert(host.clone()));
            profiles.video_mirrors.insert(resolver, hosts);
        }
        for rule in self.drivers {
            profiles.drivers.insert(rule.profile, rule.driver);
        }
        Ok(())
    }
}

fn streamvix_public_defaults(root: &Path) -> Vec<(&'static str, String)> {
    let providers = [
        ("adn", "altadefinizione", "BASE_URL"),
        ("cinemacity", "cinemacity", "BASE_URL"),
        ("toon", "toonitalia", "BASE_URL"),
        ("toonitalia", "toonitalia", "BASE_URL"),
        ("vidxgo", "vidxgo", "VD_DOMAIN"),
        ("guardahd", "guardahd", "base"),
        ("cb01", "cb01", "baseFilm"),
    ];
    providers.into_iter().flat_map(|(name, profile, variable)| {
        let pattern = format!(r#"(?m)^[ \t]*(?:const |private (?:readonly )?){variable}\s*=[^\r\n'"`]*['"](https?://[a-zA-Z0-9.-]+)['"]"#);
        file(root, &format!("src/providers/{name}-provider.ts")).ok().into_iter()
            .flat_map(move |text| captures(&pattern, &text).into_iter().map(move |url| (profile, url)))
    }).collect()
}

fn drama_origin(format: &Format, root: &Path) -> Result<(String, &'static str)> {
    if matches!(format, Format::DramaEmbedApi) {
        let config = file(root, "src/config.js")?;
        let pattern = r#"(?m)^[ \t]*apiUrl\s*:\s*process\.env\.PHIM4K_API_URL\s*\|\|\s*['"](https://[^'"\s/]+/api/?)['"]"#;
        let found = captures(pattern, &config);
        ensure!(found.len() == 1, "Origine univoca dell'API drama assente");
        let mut url = Url::parse(&found[0])?;
        ensure!(url.port().is_none() && url.domain().is_some(), "Origine API drama non valida");
        url.set_path("/");
        return Ok((url.to_string(), "drama_embed_api"));
    }
    let (path, property, profile) = match format {
        Format::DramaJavascript => (
            "kissasian/kissasian.js", r"(?:const|let|var)\s+BASE",
            "drama_public_player",
        ),
        Format::DramaKotlin => (
            "DramaDizilerim/src/main/kotlin/com/lykia/DramaDizilerim.kt", r"override\s+var\s+mainUrl",
            "drama_episode_query",
        ),
        Format::DramaEpisodeIndex => (
            "Dubbindo/src/main/kotlin/com/byayzen/Dubbindo.kt", r"override\s+var\s+mainUrl",
            "drama_episode_index",
        ),
        Format::DramaTmdbJson => (
            "src/source/kkphim.ts", r"readonly\s+baseUrl",
            "drama_tmdb_json",
        ),
        Format::DramaCatalogApi => (
            "src/utils/constant.ts", r"export\s+const\s+ASIANTV_ORIGIN",
            "drama_catalog_api",
        ),
        _ => bail!("Formato catalogo drama non supportato"),
    };
    let text = file(root, path)?;
    let pattern = format!(r#"(?m)^[ \t]*{property}\s*=\s*['"](https://[^'"\s/]+/?)['"]"#);
    let mut declared: BTreeSet<_> = captures(&pattern, &text).iter().filter_map(|value| {
        let address = crate::address(value)?;
        let url = Url::parse(&address).ok()?;
        (url.path() == "/" && url.port().is_none()).then_some(address)
    }).collect();
    ensure!(declared.len() == 1, "Origine univoca del catalogo drama assente");
    Ok((declared.pop_first().unwrap(), profile))
}

fn source_profiles(format: &Format, root: &Path, addresses: &[String]) -> Result<Profiles> {
    let mut profiles = Profiles::default();
    match format {
        Format::Stream4me => {
            let data = json(root, "channels.json")?;
            if let Some(entries) = data["direct"].as_object() {
                for (id, value) in entries {
                    for address in scalar_or_list(value) {
                        profiles.provider(address, id);
                    }
                }
            }
            for (id, address) in stream4me_torrent_channels(root) {
                profiles.provider(&address, id);
            }
            for server in STREAM4ME_VIDEO_SERVERS {
                if let Ok(data) = json(root, &format!("servers/{server}.json")) {
                    for (host, resolver) in stream4me_video_domains(server, &data) {
                        profiles.video.insert(host, resolver);
                    }
                    let mirrors = stream4me_video_mirrors(server, &data);
                    if !mirrors.is_empty() {
                        profiles.video_mirrors.insert((*server).to_owned(), mirrors);
                    }
                }
            }
        }
        Format::Cloudstream => {
            let declarations = cloudstream_source_lines(root)?;
            for (module, source_path, line) in declarations.lines().filter_map(cloudstream_line) {
                let profile = cloudstream_profile(module, source_path);
                for address in captures(KOTLIN_DECLARATION, line) {
                    profiles.provider(&address, &profile);
                }
            }
        }
        Format::Streamload => {
            let data = json(root, "domains.json")?;
            if let Some(services) = data["services"].as_object() {
                for (id, service) in services {
                    for address in scalar_or_list(&service["primary"])
                        .into_iter()
                        .chain(scalar_or_list(&service["fallbacks"]))
                    {
                        profiles.provider(address, id);
                    }
                }
            }
        }
        Format::Downloader | Format::StreamingcommunityApi => {
            let profile = if matches!(format, Format::Downloader) {
                "animeunity"
            } else {
                "streamingcommunity"
            };
            for address in addresses {
                profiles.provider(address, profile);
            }
        }
        Format::Streamvix => {
            for path in ["config/domains.json", "config/provider_urls.json"] {
                let data = json(root, path)?;
                if let Some(entries) = data.as_object() {
                    for (id, value) in entries {
                        if id == "mapping_api" {
                            continue;
                        }
                        for address in scalar_or_list(value) {
                            profiles.provider(address, id);
                        }
                    }
                }
            }
            for (id, address) in streamvix_public_defaults(root) {
                profiles.provider(&address, id);
            }
            // Import only public hostname data from known extractor declarations.
            let extractors = [
                (
                    "doodstream",
                    r#"(?:DOOD_PRIMARY|DOOD_FALLBACKS)\s*=([^;]+)"#,
                ),
                ("streamhg", r#"STREAMHG_HOST_RE\s*=\s*/\(([^)]+)\)"#),
            ];
            for (id, declaration) in extractors {
                let Ok(source) = file(root, &format!("src/extractors/{id}.ts")) else {
                    continue;
                };
                for names in captures(declaration, &source) {
                    for domain in video_hosts(id, &names) {
                        profiles.video.insert(domain, id.to_owned());
                    }
                }
            }
        }
        Format::DramaTmdbJson => {
            for source in [Format::DramaTmdbJson, Format::DramaCatalogApi] {
                let (origin, profile) = drama_origin(&source, root)?;
                profiles.provider(&origin, profile);
            }
        }
        Format::DramaJavascript | Format::DramaKotlin | Format::DramaEpisodeIndex | Format::DramaCatalogApi | Format::DramaEmbedApi => {
            let (origin, profile) = drama_origin(format, root)?;
            profiles.provider(&origin, profile);
        }
        Format::Corsaronero => {
            for address in addresses {
                profiles.provider(address, "ilcorsaronero");
            }
        }
        Format::Torrentio | Format::Corsaroviola => {
            let id = if matches!(format, Format::Torrentio) {
                "torrentio"
            } else {
                "ilcorsaroviola"
            };
            for address in addresses {
                profiles.provider(address, id);
            }
        }
    }
    Ok(profiles)
}

const STREAM4ME_VIDEO_SERVERS: &[&str] = &[
    "clipwatching",
    "deltabit",
    "doodstream",
    "dropload",
    "filemoon",
    "lulustream",
    "maxstream",
    "mixdrop",
    "mp4upload",
    "onlystream",
    "playtube",
    "sendvid",
    "streamhide",
    "streamhg",
    "streamlare",
    "streamruby",
    "streamsb",
    "streamtape",
    "streamwish",
    "streamz",
    "supervideo",
    "turbovid",
    "upstream",
    "uqload",
    "userload",
    "vidcloud",
    "vidhide",
    "vidmoly",
    "vidoza",
    "vixcloud",
    "vixsrc",
    "voe",
    "vupplayer",
    "wolfstream",
    "wstream",
];

fn stream4me_video_domains(server: &str, data: &Value) -> Vec<(String, String)> {
    if data["active"].as_bool() != Some(true) {
        return Vec::new();
    }
    let resolver = if server == "vidhide" {
        "streamhg"
    } else {
        server
    };
    let literal =
        Regex::new(r"^(?:\(https\?://|https\?://|\()?([a-z0-9-]+(?:\\.[a-z0-9-]+)+)/").unwrap();
    data.pointer("/find_videos/patterns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            let target = entry["url"]
                .as_str()
                .and_then(|value| Url::parse(value).ok())
                .filter(|url| {
                    url.scheme() == "https" && url.username().is_empty() && url.password().is_none()
                })
                .and_then(|url| url.domain().map(str::to_owned));
            let input = entry["pattern"]
                .as_str()
                .and_then(|value| literal.captures(value))
                .map(|parts| parts[1].replace(r"\.", "."));
            target.into_iter().chain(input)
        })
        .filter(|host| host.contains('.'))
        .map(|host| (host, resolver.to_owned()))
        .collect()
}

// Import only declared /e/ URLs with a single captured public video identifier.
fn stream4me_video_mirrors(server: &str, data: &Value) -> Vec<String> {
    if data["active"].as_bool() != Some(true)
        || !matches!(server, "filemoon" | "mixdrop" | "streamtape" | "supervideo")
    {
        return Vec::new();
    }
    let template = Regex::new(r"^https://([a-z0-9-]+(?:\.[a-z0-9-]+)+)/e/\\1$").unwrap();
    let mut hosts = Vec::new();
    for value in data
        .pointer("/find_videos/patterns")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(parts) = value["url"]
            .as_str()
            .and_then(|value| template.captures(value))
        {
            if !hosts.iter().any(|host| host == &parts[1]) {
                hosts.push(parts[1].to_owned());
            }
        }
    }
    hosts
}

fn scalar_or_list(value: &Value) -> Vec<&str> {
    if let Some(text) = value.as_str() {
        vec![text]
    } else {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }
}

fn video_hosts(id: &str, declaration: &str) -> Vec<String> {
    if id == "doodstream" {
        return captures(r#"https://([a-z0-9.-]+)"#, declaration);
    }
    declaration
        .split('|')
        .filter(|host| {
            !host.is_empty()
                && host
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
        .map(str::to_owned)
        .collect()
}

fn corsaroviola_defaults(text: &str) -> Result<Vec<String>> {
    let (presets, _) = text
        .split_once("envBase: 'IL_CORSARO_VIOLA_URL'")
        .context("Configurazione Corsaro Viola assente")?;
    let (_, default) = presets
        .rsplit_once("default:")
        .context("Dominio predefinito assente")?;
    let (values, _) = default.split_once(']').context("Lista domini assente")?;
    Ok(captures(r"https://([a-zA-Z0-9.-]+)", values))
}

fn cloudstream_source_lines(root: &Path) -> Result<String> {
    git(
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
    )
}

fn cloudstream_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut parts = line.strip_prefix("FETCH_HEAD:")?.splitn(3, ':');
    let path = parts.next()?;
    let module = path.split_once('/')?.0;
    parts.next()?;
    Some((module, path, parts.next()?))
}

fn cloudstream_profile(module: &str, path: &str) -> String {
    let module: String = module
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| byte.to_ascii_lowercase() as char)
        .collect();
    let profile = module.strip_suffix("provider").unwrap_or(&module);
    match profile {
        "altadefinizione" if path.ends_with("AltaDefinizioneV2.kt") => "altadefinizione01".into(),
        "altadefinizione" => "altadefinizione_kotlin".into(),
        "casacinema" => "casacinema_kotlin".into(),
        "corsaronero" => "corsaronero_kotlin".into(),
        _ => profile.into(),
    }
}

fn cloudstream_logos(root: &Path) -> Result<Logos> {
    let declarations = cloudstream_source_lines(root)?;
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
        cloudstream_line(line).map(|(module, _, value)| (module.to_owned(), value.to_owned()))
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
            Self::DramaTmdbJson => [Self::DramaTmdbJson, Self::DramaCatalogApi]
                .iter()
                .map(|source| drama_origin(source, root).map(|(origin, _)| origin))
                .collect(),
            Self::DramaJavascript | Self::DramaKotlin | Self::DramaEpisodeIndex | Self::DramaCatalogApi | Self::DramaEmbedApi => {
                let (origin, _) = drama_origin(self, root)?;
                Ok(vec![origin])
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
                urls.extend(
                    streamvix_public_defaults(root)
                        .into_iter()
                        .map(|(_, url)| url),
                );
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
            Self::Corsaroviola => {
                let text = file(root, "packages/core/src/config/schema/presets.ts")?;
                let domains = corsaroviola_defaults(&text)?;
                Ok(domains
                    .into_iter()
                    .map(|host| format!("https://{host}/manifest.json"))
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
    fn reads_rule_changes_from_the_latest_fetched_git_revision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "--quiet"]).unwrap();
        let candidate = |text| {
            std::fs::write(root.join("provider-rules.json"), text).unwrap();
            git(root, &["add", "--", "provider-rules.json"]).unwrap();
            git(root, &[
                "-c", "user.name=Rule Test", "-c", "user.email=rules@example.invalid",
                "-c", "commit.gpgsign=false", "-c", "core.hooksPath=.git/no-hooks",
                "commit", "--quiet", "-m", "Update test rules",
            ]).unwrap();
            let revision = git(root, &["rev-parse", "HEAD"]).unwrap();
            std::fs::write(root.join(".git/FETCH_HEAD"), revision).unwrap();
        };
        let addresses = vec!["https://media.example.org/".to_owned()];
        let mut profiles = Profiles::default();
        profiles.provider(&addresses[0], "primary");
        profiles.provider("https://other.example.org", "alternative");

        candidate(r#"{"version":1,"providers":{"media.example.org":"primary"}}"#);
        rule_pack(root).unwrap().unwrap().apply(&addresses, &mut profiles).unwrap();
        assert_eq!(profiles.providers["media.example.org"], "primary");

        candidate(r#"{"version":1,"providers":{"media.example.org":"alternative"}}"#);
        rule_pack(root).unwrap().unwrap().apply(&addresses, &mut profiles).unwrap();
        assert_eq!(profiles.providers["media.example.org"], "alternative");

        candidate(r#"{"version":1,"script":"untrusted-field"}"#);
        assert!(rule_pack(root).is_err());
    }

    #[test]
    fn imports_versioned_rules_only_after_validating_the_entire_document() {
        let addresses = vec!["https://media.example.org/".to_owned()];
        let mut profiles = Profiles::default();
        profiles.provider(&addresses[0], "primary");
        profiles.provider("https://other.example.org", "alternative");
        profiles.video.insert("video.example.org".into(), "shared".into());
        let valid: RulePack = serde_json::from_str(
            r#"{"version":1,"providers":{"media.example.org":"alternative"},"video":{"mirror.example.org":"shared"},"candidates":{"media.example.org":["primary","primary"]},"video_mirrors":{"shared":["mirror.example.org"]}}"#,
        ).unwrap();
        valid.apply(&addresses, &mut profiles).unwrap();
        assert_eq!(profiles.providers["media.example.org"], "alternative");
        assert_eq!(profiles.candidates["media.example.org"], ["alternative", "primary"]);
        assert_eq!(profiles.video["mirror.example.org"], "shared");
        assert_eq!(profiles.video_mirrors["shared"], ["mirror.example.org"]);

        let bad: RulePack = serde_json::from_str(
            r#"{"version":1,"providers":{"media.example.org":"primary"},"video":{"127.0.0.1":"shared"}}"#,
        ).unwrap();
        assert!(bad.apply(&addresses, &mut profiles).is_err());
        assert_eq!(profiles.providers["media.example.org"], "alternative");
        for invalid in [
            r#"{"version":2}"#,
            r#"{"version":1,"providers":{"foreign.example.org":"alternative"}}"#,
            r#"{"version":1,"video":{"foreign.example.org":"unknown"}}"#,
            r#"{"version":1,"providers":{"www.mtv.com":"alternative"}}"#,
            r#"{"version":1,"video_mirrors":{"shared":["unknown.example.org"]}}"#,
        ] {
            let rule: RulePack = serde_json::from_str(invalid).unwrap();
            assert!(rule.apply(&addresses, &mut profiles).is_err(), "{invalid}");
        }
        assert!(serde_json::from_str::<RulePack>(r#"{"version":1,"command":"anything"}"#).is_err());
    }

    #[test]
    fn carries_driver_rules_into_the_profiles_without_touching_the_sidecar() {
        let addresses = vec!["https://media.example.org/".to_owned()];
        let mut profiles = Profiles::default();
        profiles.provider(&addresses[0], "primary");
        profiles.provider("https://other.example.org", "alternative");

        let pack: RulePack = serde_json::from_str(
            r#"{"version":1,"drivers":[{"profile":"primary","driver":{"mode":"web","site":"esempio"}}]}"#,
        ).unwrap();
        pack.apply(&addresses, &mut profiles).unwrap();
        assert_eq!(
            profiles.drivers["primary"],
            serde_json::json!({"mode": "web", "site": "esempio"})
        );
        // Il campo è #[serde(skip)]: il sidecar dei profili non cambia.
        let text = serde_json::to_string(&profiles).unwrap();
        assert!(!text.contains("drivers") && !text.contains("esempio"));

        // Un profilo ignoto invalida il documento senza applicare nulla.
        let bad: RulePack = serde_json::from_str(
            r#"{"version":1,"providers":{"other.example.org":"alternative"},"drivers":[{"profile":"fantasma","driver":{"mode":"web"}}]}"#,
        ).unwrap();
        assert!(bad.apply(&addresses, &mut profiles).is_err());
        assert_eq!(profiles.drivers.len(), 1);

        // Nella fusione vince la prima regola dichiarata.
        let mut other = Profiles::default();
        other.drivers.insert("primary".into(), serde_json::json!({"mode": "auto"}));
        profiles.merge(other);
        assert_eq!(
            profiles.drivers["primary"],
            serde_json::json!({"mode": "web", "site": "esempio"})
        );
    }

    #[test]
    fn reads_viola_default_before_its_environment_option() {
        let config = "default: ['https://icv.example.org'], envBase: 'IL_CORSARO_VIOLA_URL', default: ['https://other.example.org']";
        assert_eq!(corsaroviola_defaults(config).unwrap(), ["icv.example.org"]);
    }

    #[test]
    fn imports_host_data_without_running_the_extractor() {
        assert_eq!(
            video_hosts("doodstream", "['https://dood.to', 'https://dood.watch']"),
            ["dood.to", "dood.watch"]
        );
        assert_eq!(
            video_hosts("streamhg", "streamhg|newhost|[a-z]"),
            ["streamhg", "newhost"]
        );
    }

    #[test]
    fn accepts_only_plain_public_embed_templates() {
        let data = serde_json::json!({"active": true, "find_videos": {"patterns": [
            {"pattern": r"old\.example/e/([a-z0-9]+)", "url": r"https://new.example/e/\1"},
            {"url": r"https://new.example/api/\1"},
            {"url": r"https://new.example/e/\1?other=x"},
            {"url": r"https://\1/e/\2"}
        ]}});
        assert_eq!(stream4me_video_mirrors("mixdrop", &data), ["new.example"]);
        assert!(stream4me_video_mirrors("unknown", &data).is_empty());
        let domains = stream4me_video_domains("mixdrop", &data);
        assert!(domains.iter().any(|(domain, _)| domain == "old.example"));
    }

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
