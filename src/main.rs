mod catalogue;
mod page;
mod rules;
mod sources;

use anyhow::{Context, Result, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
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
    "mtv.com",
    "mtv.it",
    "github.com",
    "github.io",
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
type Snapshot = BTreeMap<String, SnapshotEntry>;

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum SnapshotEntry {
    Current {
        addresses: Addresses,
        profiles: sources::Profiles,
        logos: sources::Logos,
    },
    Legacy(Addresses),
}

impl SnapshotEntry {
    fn addresses(&self) -> &Addresses {
        match self {
            Self::Current { addresses, .. } | Self::Legacy(addresses) => addresses,
        }
    }
}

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
    let mut previous: Snapshot = match fs::read(SNAPSHOT) {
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
    let mut updated = 0;
    for (id, result) in results {
        let result = result.and_then(|(values, icons, source_profiles)| {
            let addresses: Addresses = values.iter().filter_map(|value| address(value)).collect();
            ensure!(!addresses.is_empty(), "nessun indirizzo valido dichiarato");
            Ok((addresses, icons, source_profiles))
        });
        match result {
            Ok((addresses, logos, profiles)) => {
                println!("{id}  {} indirizzi", addresses.len());
                snapshot.insert(id.clone(), SnapshotEntry::Current { addresses, profiles, logos });
                updated += 1;
            }
            Err(error) => {
                if let Some(entry) = previous.remove(id) {
                    eprintln!(
                        "{id}  {error:#}. Mantenute le regole valide per {} indirizzi",
                        entry.addresses().len()
                    );
                    snapshot.insert(id.clone(), entry);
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
        .flat_map(SnapshotEntry::addresses)
        .filter_map(|value| address(value))
        .collect();
    let mut legacy_hosts = BTreeSet::new();
    for source in &sources {
        match snapshot.get(&source.id) {
            Some(SnapshotEntry::Current { profiles: rules, logos: icons, .. }) => {
                profiles.merge(rules.clone());
                for (key, icon) in icons {
                    logos.entry(key.clone()).or_insert_with(|| icon.clone());
                }
            }
            Some(SnapshotEntry::Legacy(addresses)) => legacy_hosts.extend(hosts(addresses)),
            None => {},
        }
    }
    // Old snapshots contain just URLs. Preserve their profiles during the first migration.
    if !legacy_hosts.is_empty() {
        let mut legacy = fs::read("provider-profiles.json")
            .ok().and_then(|bytes| serde_json::from_slice::<sources::Profiles>(&bytes).ok())
            .unwrap_or_default();
        legacy.providers.retain(|host, _| legacy_hosts.contains(host));
        legacy.candidates.retain(|host, _| legacy_hosts.contains(host));
        profiles.merge(legacy);
    }
    // Source revisions are retained in the generator snapshot only.
    let proof = serde_json::to_string_pretty(&rules::evidence(&profiles))? + "\n";
    let redirects = fs::read("provider-redirects.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (urls, mut redirects) = catalogue::refresh(urls, &mut profiles, redirects);
    redirects.retain(|source, row| {
        !excluded_address(source) && !excluded_address(&row.target)
    });
    let (vod, live) = catalogue::split_live(urls.clone(), &profiles);
    let list = render(&vod)?;
    let data = serde_json::to_string_pretty(&snapshot)? + "\n";
    let known_domains = hosts(&urls);
    profiles
        .providers
        .retain(|host, _| known_domains.contains(host));
    profiles
        .candidates
        .retain(|host, _| known_domains.contains(host));
    profiles.video.retain(|host, _| !excluded_host(host));
    profiles.video_mirrors.retain(|_, hosts| {
        hosts.retain(|host| !excluded_host(host));
        !hosts.is_empty()
    });
    logos.retain(|host, icon| !excluded_host(host) && !excluded_address(icon));
    let emitted = rules::from_profiles(&profiles);
    let rules_index = serde_json::to_string_pretty(&emitted)? + "\n";
    rules::vet(rules_index.as_bytes())?;
    profiles.revisions.clear();
    let sidecars = [
        ("provider-rules.json", rules_index),
        ("provider-live.json", serde_json::to_string_pretty(&live)? + "\n"),
        ("provider-redirects.json", serde_json::to_string_pretty(&redirects)? + "\n"),
        ("provider-profiles.json", serde_json::to_string_pretty(&profiles)? + "\n"),
        ("provider-logos.json", serde_json::to_string_pretty(&logos)? + "\n"),
    ];
    for (name, value) in &sidecars {
        ensure!(value.len() <= MAX_BYTES, "{name} supera 256 KiB");
    }
    for (name, value) in sidecars {
        write_atomic(Path::new(name), value.as_bytes())?;
    }
    write_atomic(Path::new("provider.txt"), list.as_bytes())?;
    write_atomic(Path::new(SNAPSHOT), data.as_bytes())?;
    write_atomic(Path::new("storico/evidenze.json"), proof.as_bytes())?;
    let summary = catalogue::summarize(&redirects);
    if !summary.is_empty() {
        let line = summary
            .iter()
            .map(|(kind, count)| format!("{kind}={count}"))
            .collect::<Vec<_>>()
            .join(" ");
        println!("diagnosi {line}");
    }
    println!(
        "provider.txt  {} URL VOD, {} live da {updated}/{} fonti aggiornate",
        vod.len(),
        live.len(),
        sources.len()
    );
    Ok(())
}

fn hosts(addresses: &Addresses) -> BTreeSet<String> {
    addresses.iter().filter_map(|value| {
        let url = Url::parse(value).ok()?;
        url.domain().map(|host| host.trim_start_matches("www.").to_owned())
    }).collect()
}

fn excluded_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    EXCLUDED_HOSTS.iter().any(|excluded| {
        host == *excluded
            || host.strip_suffix(excluded).is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn excluded_address(value: &str) -> bool {
    Url::parse(value).ok().is_some_and(|url| url.domain().is_some_and(excluded_host))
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
        || excluded_host(host)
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
    let directory = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(directory)?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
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
            "https://www.mtv.com",
            "https://www.mtv.it",
            "https://www.la7play.it",
            "https://github.com/Gian-Fr/ItalianProvider",
            "https://iptv-org.github.io/iptv/",
            "https://raw.githubusercontent.com/iptv-org/iptv/master/README.md",
            "ftp://archive.org",
        ] {
            assert_eq!(address(value), None, "{value}");
        }
    }

    #[test]
    fn reads_old_snapshots_and_preserves_the_rules_of_each_source() {
        let old = r#"{"example/repo":["https://media.example.org/"]}"#;
        let mut snapshot: Snapshot = serde_json::from_str(old).unwrap();
        let entry = snapshot.remove("example/repo").unwrap();
        assert_eq!(entry.addresses(), &Addresses::from(["https://media.example.org/".into()]));

        let mut profiles = sources::Profiles::default();
        profiles.providers.insert("media.example.org".into(), "generic".into());
        profiles.revisions.insert("example/repo".into(), "local-revision".into());
        let current = SnapshotEntry::Current {
            addresses: entry.addresses().clone(),
            profiles,
            logos: sources::Logos::new(),
        };
        let persisted = serde_json::to_string(&current).unwrap();
        let restored: SnapshotEntry = serde_json::from_str(&persisted).unwrap();
        let SnapshotEntry::Current { mut profiles, .. } = restored else {
            panic!("regole perse dopo il ripristino");
        };
        assert_eq!(profiles.providers["media.example.org"], "generic");
        assert_eq!(profiles.revisions["example/repo"], "local-revision");
        profiles.revisions.clear();
        let public = serde_json::to_string(&profiles).unwrap();
        assert!(!public.contains("example/repo"));
        assert!(!public.contains("revisions"));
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
