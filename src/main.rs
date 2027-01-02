mod catalogue;
mod conoscenze;
mod page;
mod rules;
mod sources;
mod telegram;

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
    let mut urls: Addresses = snapshot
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
    let mut redirects = fs::read("provider-redirects.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    // Conoscenze curate: nomi di profilo verificati, sostituzioni di dominio e
    // esclusioni. Correggono le fonti senza dipendere da esse e registrano le
    // sostituzioni come redirect verificati per il motore.
    let conoscenze = conoscenze::Conoscenze::read(Path::new("conoscenze.json"))?;
    if let Some(conoscenze) = &conoscenze {
        urls = apply_conoscenze(urls, &mut profiles, &mut logos, &mut redirects, conoscenze);
        // Indirizzi curati che nessuna fonte dichiara: entrano nella lista come
        // qualsiasi altro URL e passano dagli stessi cammini dichiarati a mano.
        urls.extend(conoscenze.aggiunte.iter().cloned());
        // Cammini dichiarati a mano: la home di alcuni siti è solo un guscio che
        // il browser riempie a valle; l'indirizzo del provider nel feed passa al
        // percorso del catalogo, dove il catalogo è renderizzato dal server.
        urls = urls
            .into_iter()
            .map(|value| {
                let Ok(mut parsed) = Url::parse(&value) else {
                    return value;
                };
                let host = parsed.host_str().map(str::to_owned);
                let Some(path) = host
                    .as_deref()
                    .and_then(|host| conoscenze.cammini.get(host).map(String::as_str))
                else {
                    return value;
                };
                parsed.set_path(path);
                parsed.to_string()
            })
            .collect();
    }
    let (mut urls, mut redirects) = catalogue::refresh(urls, &mut profiles, redirects);
    redirects.retain(|source, row| {
        !excluded_address(source) && !excluded_address(&row.target)
    });
    if let Some(conoscenze) = &conoscenze {
        for (canale, cfg) in &conoscenze.canali {
            match telegram::dominio(canale, &cfg.prefisso) {
                Ok(host) => {
                    urls = apply_canale(urls, &mut profiles, &cfg.prefisso, &cfg.profilo, &host);
                }
                Err(error) => {
                    eprintln!("canale {canale}  {error:#}");
                }
            }
        }
    }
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
    let adapter_index = serde_json::to_string_pretty(&rules::adapters(&profiles))? + "\n";
    rules::vet(rules_index.as_bytes())?;
    profiles.revisions.clear();
    let sidecars = [
        ("provider-rules.json", rules_index),
        ("provider-adapters.json", adapter_index),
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

/// Applica le conoscenze curate: rinomina i profili, sostituisce i domini morti
/// con i loro successori verificati e scarta gli host esclusi. Le sostituzioni
/// vengono registrate anche nella cronologia dei redirect come "sostituito".
fn apply_conoscenze(
    urls: Addresses,
    profiles: &mut sources::Profiles,
    logos: &mut sources::Logos,
    redirects: &mut catalogue::History,
    conoscenze: &conoscenze::Conoscenze,
) -> Addresses {
    let providers = conoscenze.providers();
    let sostituzioni = conoscenze.sostituzioni();
    let esclusi: BTreeSet<String> = conoscenze.esclusi().into_iter().collect();
    let mut sostituite: Vec<(String, String)> = Vec::new();
    let mut filtrate = Addresses::new();
    for (host, profile) in &providers {
        profiles.providers.insert(host.clone(), profile.clone());
        let alternatives = profiles.candidates.entry(host.clone()).or_default();
        if !alternatives.iter().any(|known| known == profile) {
            alternatives.push(profile.clone());
        }
    }
    // Le sostituzioni possono formare catene: un dominio ne sostituisce un
    // altro che a sua volta ha un successore verificato. Si ripassa sulla
    // lista fino a quando ogni host ha raggiunto il suo successore finale;
    // il limite di profondita' blocca anche eventuali cicli.
    let mut lavoro: Vec<(String, usize)> = urls.into_iter().map(|value| (value, 0)).collect();
    while let Some((value, profondita)) = lavoro.pop() {
        let Some(url) = Url::parse(&value).ok() else {
            filtrate.insert(value);
            continue;
        };
        let Some(host) = url
            .domain()
            .map(|host| host.trim_start_matches("www.").to_owned())
        else {
            filtrate.insert(value);
            continue;
        };
        if esclusi.contains(&host) {
            continue;
        }
        let Some(target) = sostituzioni
            .get(&host)
            .filter(|target| target.as_str() != host.as_str())
        else {
            filtrate.insert(value);
            continue;
        };
        let mut next = url;
        if next.set_host(Some(target.as_str())).is_err() {
            filtrate.insert(value);
            continue;
        }
        let profile = providers
            .get(target)
            .cloned()
            .or_else(|| profiles.providers.get(&host).cloned());
        if let Some(profile) = profile {
            profiles.providers.insert(target.clone(), profile.clone());
            let alternatives = profiles.candidates.entry(target.clone()).or_default();
            if !alternatives.iter().any(|known| known == &profile) {
                alternatives.push(profile);
            }
        }
        sostituite.push((value.clone(), next.clone().into()));
        let next_value: String = next.into();
        if profondita < sostituzioni.len() {
            lavoro.push((next_value, profondita + 1));
        } else {
            filtrate.insert(next_value);
        }
    }
    // I successori verificati restano in lista anche quando la fonte li ha
    // dimenticati: la sostituzione non e' solo una correzione ma un'aggiunta.
    let host_of = |value: &String| -> Option<String> {
        Url::parse(value)
            .ok()
            .and_then(|url| url.domain().map(str::to_owned))
            .map(|host| host.trim_start_matches("www.").to_owned())
    };
    for grezzo in sostituzioni.values() {
        // Le chiavi delle sostituzioni e gli esclusi sono normalizzati senza
        // `www.`, i valori no: il target si normalizza prima dei confronti,
        // altrimenti un successore escluso con "www." rientrava in lista.
        let target = grezzo.trim_start_matches("www.");
        // Un target che ha a sua volta un successore non e' finale: nella
        // lista entra solo il successore ultimo della catena.
        if sostituzioni.contains_key(target) {
            continue;
        }
        if esclusi.iter().any(|host| host == target)
            || filtrate
                .iter()
                .any(|value| host_of(value).is_some_and(|host| host == target))
        {
            continue;
        }
        filtrate.insert(format!("https://{grezzo}/"));
    }
    // Adattatori dichiarati a mano: collegano un profilo già noto al driver del
    // motore (permettono, ad esempio, di usare il catalogo JSON di un sito
    // il cui HTML è solo un guscio). Un profilo ignoto viene ignorato.
    for (profile, driver) in &conoscenze.drivers {
        let noto = profiles
            .providers
            .values()
            .chain(profiles.candidates.values().flatten())
            .any(|known| known == profile);
        if noto {
            profiles.drivers.insert(profile.clone(), driver.clone());
        }
    }
    profiles.relays = conoscenze.relays.clone();
    // Player dichiarati a mano: host di embed che il motore non riconosce da
    // solo ma che il profilo del driver sa usare. Arrivano nel motore come
    // video_aliases nel sidecar dei profili.
    for (host, resolver) in conoscenze.player() {
        profiles.video.insert(host, resolver);
    }
    profiles.providers.retain(|host, _| !esclusi.contains(host));
    profiles.candidates.retain(|host, _| !esclusi.contains(host));
    logos.retain(|host, _| !esclusi.contains(host));
    for (origin, target) in sostituite {
        redirects.insert(
            origin,
            catalogue::Observation {
                target,
                decision: "sostituito".to_owned(),
            },
        );
    }
    filtrate
}

/// Sostituisce nella lista finale tutti gli URL il cui host inizia con `prefisso`
/// con una sola copia di `https://{nuovo_host}/` e registra `profilo` nelle mappe.
fn apply_canale(
    urls: Addresses,
    profiles: &mut sources::Profiles,
    prefisso: &str,
    profilo: &str,
    nuovo_host: &str,
) -> Addresses {
    let mut filtrate = Addresses::new();
    for value in urls {
        let corrisponde = Url::parse(&value)
            .ok()
            .and_then(|url| url.domain().map(|host| host.trim_start_matches("www.").to_owned()))
            .is_some_and(|host| host.starts_with(prefisso));
        if !corrisponde {
            filtrate.insert(value);
        }
    }
    let host_finale = nuovo_host.trim_start_matches("www.").to_owned();
    filtrate.insert(format!("https://{host_finale}/"));
    profiles
        .providers
        .insert(host_finale.clone(), profilo.to_owned());
    let alternatives = profiles.candidates.entry(host_finale).or_default();
    if !alternatives.iter().any(|known| known == profilo) {
        alternatives.push(profilo.to_owned());
    }
    filtrate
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
    fn apply_conoscenze_rinomina_sostituisce_ed_esclude() {
        let value: conoscenze::Conoscenze = serde_json::from_str(
            r#"{"schema":1,
                 "providers":{"cb01.exchange":"cb01","vivo.example":"casacinema"},
                 "sostituzioni":{"morto.example":"erede.example","cambio.example":"vivo.example",
                                 "parcheggiato.example":"altrove.example",
                                 "dimenticato.example":"successore.example"},
                 "esclusi":["www.scarto.example"]}"#,
        )
        .unwrap();
        let mut profiles = sources::Profiles::default();
        profiles.providers.insert("morto.example".into(), "casacinema".into());
        profiles.providers.insert("scarto.example".into(), "generic".into());
        let mut logos = sources::Logos::new();
        logos.insert("scarto.example".into(), "https://logo.example/x.png".into());
        let mut redirects = catalogue::History::new();
        let urls = Addresses::from([
            "https://cb01.exchange/".to_string(),
            "https://morto.example/vecchia-pagina".to_string(),
            "https://www.scarto.example/".to_string(),
            "https://cambio.example/".to_string(),
            "https://parcheggiato.example/".to_string(),
            "https://intatto.example/".to_string(),
        ]);
        let out = apply_conoscenze(urls, &mut profiles, &mut logos, &mut redirects, &value);
        assert!(out.contains("https://cb01.exchange/"));
        assert!(out.contains("https://erede.example/vecchia-pagina"));
        assert!(out.contains("https://vivo.example/"));
        assert!(out.contains("https://altrove.example/"));
        assert!(out.contains("https://intatto.example/"));
        // La fonte non dichiara piu' dimenticato.example: il successore entra comunque.
        assert!(out.contains("https://successore.example/"));
        assert!(!out.iter().any(|url| url.contains("dimenticato.example")));
        assert!(!out.iter().any(|url| url.contains("morto.example")));
        assert!(!out.iter().any(|url| url.contains("scarto.example")));
        assert!(!out.iter().any(|url| url.contains("cambio.example")));
        assert!(!out.iter().any(|url| url.contains("parcheggiato.example")));
        assert_eq!(profiles.providers["cb01.exchange"], "cb01");
        assert_eq!(profiles.providers["erede.example"], "casacinema");
        assert_eq!(profiles.providers["vivo.example"], "casacinema");
        assert!(profiles.providers.get("scarto.example").is_none());
        assert!(profiles
            .candidates
            .get("erede.example")
            .is_some_and(|list| list.contains(&"casacinema".to_string())));
        assert!(logos.is_empty());
        let row = &redirects["https://morto.example/vecchia-pagina"];
        assert_eq!(row.decision, "sostituito");
        assert_eq!(row.target, "https://erede.example/vecchia-pagina");
        assert_eq!(redirects["https://cambio.example/"].target, "https://vivo.example/");
        assert_eq!(redirects["https://parcheggiato.example/"].target, "https://altrove.example/");
    }

    #[test]
    fn apply_conoscenze_non_reinserisce_un_successore_escluso_con_www() {
        // Il valore di una sostituzione puo' portare "www." mentre gli esclusi
        // sono normalizzati: il successore escluso non deve rientrare in lista
        // nemmeno quando la fonte lo ha dimenticato.
        let value: conoscenze::Conoscenze = serde_json::from_str(
            r#"{"schema":1,
                 "providers":{"www.mirato.example":"generic"},
                 "sostituzioni":{"vecchio.example":"www.mirato.example"},
                 "esclusi":["www.mirato.example","mirato.example"]}"#,
        )
        .unwrap();
        let mut profiles = sources::Profiles::default();
        let mut logos = sources::Logos::new();
        let mut redirects = catalogue::History::new();
        let out =
            apply_conoscenze(Addresses::new(), &mut profiles, &mut logos, &mut redirects, &value);
        assert!(out.is_empty(), "il successore escluso e' rientrato: {out:?}");
    }

    #[test]
    fn apply_conoscenze_segue_le_catene_di_sostituzione() {
        let value: conoscenze::Conoscenze = serde_json::from_str(
            r#"{"schema":1,
                 "providers":{"primo.example":"cb01","secondo.example":"cb01","finale.example":"cb01"},
                 "sostituzioni":{"primo.example":"secondo.example","secondo.example":"finale.example"},
                 "esclusi":[]}"#,
        )
        .unwrap();
        let mut profiles = sources::Profiles::default();
        let mut logos = sources::Logos::new();
        let mut redirects = catalogue::History::new();
        let urls = Addresses::from(["https://primo.example/pagina".to_string()]);
        let out = apply_conoscenze(urls, &mut profiles, &mut logos, &mut redirects, &value);
        // La catena arriva fino al successore finale in un solo passaggio.
        assert!(out.contains("https://finale.example/pagina"));
        assert!(!out.iter().any(|url| url.contains("primo.example")));
        assert!(!out.iter().any(|url| url.contains("secondo.example")));
        // Ogni salto resta nella cronologia dei redirect come "sostituito".
        assert_eq!(
            redirects["https://primo.example/pagina"].target,
            "https://secondo.example/pagina"
        );
        assert_eq!(
            redirects["https://secondo.example/pagina"].target,
            "https://finale.example/pagina"
        );
        assert_eq!(profiles.providers["finale.example"], "cb01");
    }

    #[test]
    fn apply_conoscenze_dichiara_i_driver_dei_profili_noti() {
        let value: conoscenze::Conoscenze = serde_json::from_str(
            r#"{"schema":1,
                 "providers":{"hd4me.net":"hd4me"},
                 "drivers":{"hd4me":{"mode":"hd4me","cache_path":"cartella/"},
                            "fantasma":{"mode":"web"}}}"#,
        )
        .unwrap();
        let mut profiles = sources::Profiles::default();
        let mut logos = sources::Logos::new();
        let mut redirects = catalogue::History::new();
        let urls = Addresses::from(["https://hd4me.net/".to_string()]);
        let out = apply_conoscenze(urls, &mut profiles, &mut logos, &mut redirects, &value);
        assert!(out.contains("https://hd4me.net/"));
        // Il profilo dichiarato dalla fonte entra nei driver; uno ignoto resta fuori.
        assert_eq!(
            profiles.drivers["hd4me"],
            serde_json::json!({"mode": "hd4me", "cache_path": "cartella/"})
        );
        assert!(!profiles.drivers.contains_key("fantasma"));
        // Il driver viaggia nel documento delle regole, non nel sidecar dei profili.
        let rules = crate::rules::from_profiles(&profiles);
        assert_eq!(rules.drivers.len(), 1);
        assert_eq!(rules.drivers[0].profile, "hd4me");
        // Il driver non finisce nel sidecar dei profili (campo #[serde(skip)]).
        let text = serde_json::to_string(&profiles).unwrap();
        assert!(!text.contains("cartella/"));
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

    #[test]
    fn render_lascia_passare_il_percorso_del_catalogo() {
        let urls = Addresses::from([
            "https://esempio.info/film".into(),
            "https://altro.info/".into(),
        ]);
        assert_eq!(
            render(&urls).unwrap(),
            "https://altro.info\r\nhttps://esempio.info/film"
        );
    }

    #[test]
    fn apply_canale_sostituisce_gli_host_del_prefisso_e_aggiorna_i_profili() {
        let urls = Addresses::from([
            "https://streamingcommunityz.gratis/".into(),
            "https://streamingcommunityz.rentals/".into(),
            "https://streamingcommunityz.services/".into(),
            "https://streamingcommunityz.technology/".into(),
            "https://streaming-community.day/".into(),
        ]);
        let mut profiles = sources::Profiles::default();
        let updated = apply_canale(
            urls,
            &mut profiles,
            "streamingcommunityz",
            "streamingcommunity",
            "streamingcommunityz.rentals",
        );
        assert_eq!(
            updated,
            Addresses::from([
                "https://streaming-community.day/".into(),
                "https://streamingcommunityz.rentals/".into(),
            ])
        );
        assert_eq!(
            profiles.providers["streamingcommunityz.rentals"],
            "streamingcommunity"
        );
        assert_eq!(
            profiles.candidates["streamingcommunityz.rentals"],
            vec!["streamingcommunity"]
        );
    }
}
