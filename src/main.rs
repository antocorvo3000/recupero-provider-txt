mod catalogue;
mod sources;

use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::Write,
    path::Path,
    thread,
    time::Duration,
};
use url::Url;

const MAX_URLS: usize = 500;
const MAX_BYTES: usize = 256 * 1024;
const SNAPSHOT: &str = "snapshot.json";
const EXCLUDED_HOSTS: &[&str] = &[
    "la7.it",
    "la7play.it",
    "raiplay.it",
    "mediaset.it",
    "github.com",
    "themoviedb.org",
    "twitchtracker.com",
    "dailymotion.com",
    "dai.ly",
    "youtube.com",
    "youtu.be",
    "discord.com",
    "discord.gg",
];

#[derive(Deserialize)]
struct Source {
    id: String,
    #[serde(flatten)]
    kind: sources::Kind,
}

type Addresses = BTreeSet<String>;
type Snapshot = BTreeMap<String, Addresses>;

fn main() -> Result<()> {
    let sources: Vec<Source> = serde_json::from_slice(&fs::read("fonti.json")?)?;
    let mut ids = BTreeSet::new();
    ensure!(
        sources.iter().all(|source| ids.insert(&source.id)),
        "Una fonte è configurata più volte"
    );
    let client = Client::builder()
        .user_agent("recupero-provider-txt/0.1")
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .https_only(true)
        .build()?;
    let previous: Snapshot = match fs::read(SNAPSHOT) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("Snapshot non leggibile")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Snapshot::new(),
        Err(error) => return Err(error.into()),
    };

    let results = thread::scope(|scope| {
        let jobs: Vec<_> = sources
            .iter()
            .map(|source| {
                let client = &client;
                let job = scope.spawn(move || source.kind.read(&source.id, client));
                (&source.id, job)
            })
            .collect();
        jobs.into_iter()
            .map(|(id, job)| (id, job.join().expect("Errore nel thread della fonte")))
            .collect::<Vec<_>>()
    });

    let mut snapshot = Snapshot::new();
    let mut logos = sources::Logos::new();
    let mut profiles = sources::Profiles::default();
    let previous_profiles: sources::Profiles = fs::read("provider-profiles.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut updated = 0;
    for (id, result) in results {
        let result = result.and_then(|(values, icons, source_profiles)| {
            let addresses: Addresses = values.iter().filter_map(|value| address(value)).collect();
            ensure!(!addresses.is_empty(), "nessun indirizzo valido dichiarato");
            Ok((addresses, icons, source_profiles))
        });
        match result {
            Ok((addresses, icons, source_profiles)) => {
                println!("{id}  {} indirizzi", addresses.len());
                snapshot.insert(id.clone(), addresses);
                for (id, icon) in icons {
                    logos.entry(id).or_insert(icon);
                }
                profiles.merge(source_profiles);
                updated += 1;
            }
            Err(error) => {
                if let Some(addresses) = previous.get(id) {
                    eprintln!(
                        "{id}  {error:#}. Mantenuti {} indirizzi precedenti",
                        addresses.len()
                    );
                    snapshot.insert(id.clone(), addresses.clone());
                } else {
                    eprintln!("{id}  {error:#}. Nessuno snapshot precedente");
                }
            }
        }
    }

    ensure!(
        updated > 0,
        "Nessuna fonte aggiornata. Lista precedente conservata"
    );
    let urls: Addresses = snapshot
        .values()
        .flatten()
        .filter_map(|value| address(value))
        .collect();
    // Keep mappings for domains still present in the feed when a source is temporarily unavailable.
    let mut previous_profiles = previous_profiles;
    previous_profiles
        .candidates
        .retain(|host, _| !profiles.candidates.contains_key(host));
    profiles.merge(previous_profiles);
    let redirects = fs::read("provider-redirects.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (urls, redirects) = catalogue::refresh(urls, &mut profiles, redirects);
    let (vod, live) = catalogue::split_live(urls.clone(), &profiles);
    let list = render(&vod)?;
    let live_index = serde_json::to_string_pretty(&live)? + "\n";
    let redirect_index = serde_json::to_string_pretty(&redirects)? + "\n";
    write_atomic(Path::new("provider-live.json"), live_index.as_bytes())?;
    write_atomic(
        Path::new("provider-redirects.json"),
        redirect_index.as_bytes(),
    )?;
    let data = serde_json::to_string_pretty(&snapshot)? + "\n";
    write_atomic(Path::new("provider.txt"), list.as_bytes())?;
    write_atomic(Path::new(SNAPSHOT), data.as_bytes())?;
    if !logos.is_empty() {
        let index = serde_json::to_string_pretty(&logos)? + "\n";
        write_atomic(Path::new("provider-logos.json"), index.as_bytes())?;
    }
    let known_domains: BTreeSet<_> = urls
        .iter()
        .filter_map(|url| {
            Url::parse(url)
                .ok()?
                .domain()
                .map(|name| name.trim_start_matches("www.").to_owned())
        })
        .collect();
    profiles
        .providers
        .retain(|host, _| known_domains.contains(host));
    profiles
        .candidates
        .retain(|host, _| known_domains.contains(host));
    let index = serde_json::to_string_pretty(&profiles)? + "\n";
    write_atomic(Path::new("provider-profiles.json"), index.as_bytes())?;
    println!(
        "provider.txt  {} URL VOD, {} live da {updated}/{} fonti aggiornate",
        vod.len(),
        live.len(),
        sources.len()
    );
    Ok(())
}

fn address(value: &str) -> Option<String> {
    let value = value.trim();
    if value.contains(char::is_whitespace) {
        return None;
    }
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        return None;
    }
    let host = url.domain()?.trim_end_matches('.');
    if !host.contains('.')
        || [
            ".local",
            ".localhost",
            ".home.arpa",
            ".test",
            ".invalid",
            ".example",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
        || EXCLUDED_HOSTS.iter().any(|excluded| {
            host == *excluded
                || host
                    .strip_suffix(excluded)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
        || host == "example.com"
        || host == "example.net"
        || host == "example.org"
        || (host == "raw.githubusercontent.com"
            && !url.path().ends_with(".m3u8")
            && !url.path().ends_with(".m3u"))
    {
        return None;
    }
    url.set_fragment(None);
    Some(url.into())
}

fn render(urls: &Addresses) -> Result<String> {
    ensure!(!urls.is_empty(), "La lista è vuota");
    ensure!(urls.len() <= MAX_URLS, "La lista supera {MAX_URLS} URL");
    let list = urls
        .iter()
        .map(|url| {
            url.strip_suffix('/')
                .filter(|root| {
                    root.split_once("://")
                        .is_some_and(|(_, host)| !host.contains('/'))
                })
                .unwrap_or(url)
        })
        .collect::<Vec<_>>()
        .join("\r\n");
    ensure!(list.len() <= MAX_BYTES, "La lista supera 256 KiB");
    Ok(list)
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(".")?;
    temp.write_all(contents)?;
    temp.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_urls_and_preserves_provider_paths() {
        assert_eq!(
            address("HTTPS://MEDIA.EXAMPLE.ORG/catalog.m3u#section"),
            Some("https://media.example.org/catalog.m3u".into())
        );
        assert_eq!(
            address("https://archive.org"),
            address("https://archive.org/")
        );
    }

    #[test]
    fn excludes_local_hosts_credentials_and_ignored_providers() {
        for value in [
            "http://127.0.0.1/cat",
            "http://name.local/cat",
            "https://name:secret@archive.org",
            "https://archive.org/?token=secret",
            "https://www.raiplay.it",
            "https://mediasetinfinity.mediaset.it",
            "https://www.la7play.it",
            "https://github.com/Gian-Fr/ItalianProvider",
            "https://raw.githubusercontent.com/iptv-org/iptv/master/README.md",
            "ftp://archive.org",
        ] {
            assert_eq!(address(value), None, "{value}");
        }
    }

    #[test]
    fn renders_raw_feed_without_a_trailing_newline_or_root_slashes() {
        let urls = Addresses::from([
            "https://archive.org/".into(),
            "https://www.arte.tv/catalog/".into(),
            "https://www.arte.tv/list.m3u".into(),
        ]);
        assert_eq!(
            render(&urls).unwrap(),
            "https://archive.org\r\nhttps://www.arte.tv/catalog/\r\nhttps://www.arte.tv/list.m3u"
        );
        assert!(render(&Addresses::new()).is_err());
        let oversized = (0..=MAX_URLS)
            .map(|i| format!("https://archive.org/{i}"))
            .collect();
        assert!(render(&oversized).is_err());
    }
}
