//! Regole dichiarative emesse per il motore. Il file non contiene repository né codice.

use crate::sources::Profiles;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

const FAMILIES: &[(&str, &str)] = &[
    ("altadefinizione_kotlin", "altadefinizione"),
    ("altadefinizioneclick", "altadefinizione"),
    ("altadefinizionex", "altadefinizione"),
    ("altaregistrazione", "altadefinizionecommunity"),
    ("calcio_html", "calciostreaming"),
    ("cb01official", "cb01"),
    ("cb01one", "cb01"),
    ("cb01uno", "cb01"),
    ("cineblog001", "cb01"),
    ("cineblog01", "cb01"),
    ("direttecommunity", "calciostreaming"),
    ("dlhd", "daddylive"),
    ("eurostream", "eurostreaming"),
    ("eurostreamings", "eurostreaming"),
    ("filmsenzalimit", "filmsenzalimiti"),
    ("guardacalcio", "calciostreaming"),
    ("guardaserie_dle", "guardaserie"),
    ("guardaserie_kotlin", "guardaserie"),
    ("guardaseriecam", "guardaserie"),
    ("guardaserieicu", "guardaserie"),
    ("guardaserietv", "guardaserie"),
    ("guardaseriex", "guardaserie"),
    ("ilgeniodellostreaming_cam", "ilgeniodellostreaming"),
    ("streamingcommunityz", "streamingcommunity"),
    ("tantifilm_kotlin", "tantifilm"),
    ("tantifilmz", "tantifilm"),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub schema: u32,
    pub aliases: Vec<Named>,
    pub catalog: Vec<Catalog>,
    pub routes: Vec<Route>,
    pub priorities: Vec<Priority>,
    pub resolvers: Vec<Resolver>,
    pub origins: Vec<Origin>,
    #[serde(default)]
    pub drivers: Vec<DriverRule>,
    /// Relè esterni tentati in ordine quando il sito risponde con un muro
    /// (sidecar): `{url}` percent-codificato, `{url_raw}` grezzo.
    #[serde(default)]
    pub relays: Vec<String>,
}

/// Un profilo a cui la fonte sorgente associa esplicitamente un adattatore.
/// Il documento dell'adattatore è validato dall'applicazione, non qui.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DriverRule {
    pub profile: String,
    pub driver: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Named {
    pub profile: String,
    pub family: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub profile: String,
    pub markers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub profile: String,
    pub path: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Priority {
    pub profile: String,
    pub rank: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolver {
    pub id: String,
    pub hosts: Vec<String>,
    pub rank: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub profile: String,
    pub host: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Evidence {
    pub source: String,
    pub revision: String,
    pub files: Vec<String>,
}

pub fn family_name(profile: &str) -> &str {
    FAMILIES
        .iter()
        .find(|(name, _)| *name == profile)
        .map(|(_, family)| *family)
        .unwrap_or(profile)
}

pub fn from_profiles(profiles: &Profiles) -> Rules {
    let mut aliases: Vec<Named> = FAMILIES
        .iter()
        .map(|(profile, family)| Named {
            profile: (*profile).to_owned(),
            family: (*family).to_owned(),
        })
        .collect();
    let mut catalog: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (profile, markers) in &profiles.catalog {
        if !markers.is_empty() {
            catalog.insert(profile.clone(), markers.clone());
        }
    }
    for profile in profiles.providers.values() {
        let builtin = crate::page::builtin_markers(family_name(profile));
        if !builtin.is_empty() {
            catalog
                .entry(profile.clone())
                .or_insert_with(|| builtin.iter().map(|marker| (*marker).to_owned()).collect());
        }
    }
    let mut origins = Vec::new();
    for (host, profile) in &profiles.providers {
        if host_allowed(host) && token_ok(profile) {
            origins.push(Origin {
                profile: profile.clone(),
                host: host.clone(),
            });
        }
    }
    origins.sort_by(|left, right| left.host.cmp(&right.host));
    origins.dedup();
    origins.truncate(500);
    let mut resolvers = Vec::new();
    for (id, hosts) in &profiles.video_mirrors {
        let hosts: Vec<_> = hosts.iter().filter(|host| host_allowed(host)).cloned().take(4).collect();
        if !hosts.is_empty() && token_ok(id) {
            resolvers.push(Resolver {
                id: id.clone(),
                hosts,
                rank: 100,
            });
        }
    }
    resolvers.truncate(40);
    aliases.sort_by(|left, right| left.profile.cmp(&right.profile));
    let mut catalog: Vec<_> = catalog
        .into_iter()
        .map(|(profile, markers)| Catalog { profile, markers })
        .collect();
    catalog.sort_by(|left, right| left.profile.cmp(&right.profile));
    catalog.retain(|row| token_ok(&row.profile));
    catalog.truncate(200);
    let mut drivers: Vec<DriverRule> = profiles
        .drivers
        .iter()
        .filter(|(profile, _)| token_ok(profile))
        .map(|(profile, driver)| DriverRule {
            profile: profile.clone(),
            driver: driver.clone(),
        })
        .collect();
    drivers.truncate(200);
    Rules {
        schema: 1,
        aliases,
        catalog,
        routes: Vec::new(),
        priorities: Vec::new(),
        resolvers,
        origins,
        drivers,
        relays: profiles.relays.clone(),
    }
}

pub fn adapters(profiles: &Profiles) -> BTreeMap<String, String> {
    profiles
        .providers
        .iter()
        .map(|(host, profile)| (host.clone(), profile.clone()))
        .collect()
}

pub fn evidence(profiles: &Profiles) -> Vec<Evidence> {
    profiles
        .revisions
        .iter()
        .map(|(source, revision)| Evidence {
            source: source.clone(),
            revision: revision.clone(),
            files: consulted_files(source),
        })
        .collect()
}

fn consulted_files(source: &str) -> Vec<String> {
    let files: &[&str] = match source {
        "Stream4me/addon" => &[
            "channels.json",
            "channels/1337x.py",
            "channels/thepiratebay.py",
            "servers",
        ],
        "qwertyuiop8899/streamvix" => &[
            "config/domains.json",
            "config/provider_urls.json",
            "src/providers/adn-provider.ts",
            "src/providers/cb01-provider.ts",
            "src/providers/cinemacity-provider.ts",
            "src/providers/guardahd-provider.ts",
            "src/providers/toon-provider.ts",
            "src/providers/toonitalia-provider.ts",
            "src/providers/vidxgo-provider.ts",
        ],
        "DieGon7771/ItaliaInStreaming"
        | "Gian-Fr/ItalianProvider"
        | "doGior/doGiorsHadEnough"
        | "recloudstream/extensions" => &["*.kt"],
        "alfanowski/Streamload" => &["domains.json"],
        "EdoardoFiore/StreamingCommunity-downloader" => &["app/config.py"],
        "KastroMugnaio/StreamingCommunity_api" => &["data.json"],
        "TheBeastLT/torrentio-scraper" => &["addon/crates/addon/src/http/manifest.rs"],
        "Viren070/AIOStreams" => &["packages/core/src/config/schema/presets.ts"],
        "riklus/ilcorsaronero-stremio-addon" => &["addon.js"],
        "WizardOfXerox/VyseTV-Extensions" => &["kissasian/kissasian.js"],
        "JustSadY/Cloudstream-Lykia" => &["DramaDizilerim/src/main/kotlin/com/lykia/DramaDizilerim.kt"],
        "Kraptor123/Cs-Karma" => &["Dubbindo/src/main/kotlin/com/byayzen/Dubbindo.kt"],
        "hoangtamthai/yastream" => &["src/source/kkphim.ts", "src/source/asiantv.ts", "src/utils/constant.ts"],
        "henryhnguy/vietstream-nuvio-addon" => &["src/config.js", "src/providers/phim4k.js"],
        _ => &[],
    };
    files.iter().map(|file| (*file).to_owned()).collect()
}

pub fn vet(bytes: &[u8]) -> Result<Rules> {
    let rules: Rules = serde_json::from_slice(bytes)?;
    ensure!(rules.schema == 1, "Schema regole non supportato");
    let encoded = serde_json::to_string(&rules)?;
    ensure!(!encoded.contains("://"), "Le regole non contengono URL");
    for origin in &rules.origins {
        ensure!(host_allowed(&origin.host), "Origine non valida");
        ensure!(token_ok(&origin.profile), "Profilo non valido");
    }
    for resolver in &rules.resolvers {
        for host in &resolver.hosts {
            ensure!(host_allowed(host), "Resolver non valido");
        }
    }
    ensure!(rules.drivers.len() <= 200, "Troppi driver");
    for driver in &rules.drivers {
        ensure!(token_ok(&driver.profile), "Profilo del driver non valido");
    }
    Ok(rules)
}

pub(crate) fn token_ok(value: &str) -> bool {
    (1..=48).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn host_allowed(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower == value
        && lower.contains('.')
        && lower.len() <= 253
        && !lower.parse::<std::net::IpAddr>().is_ok()
        && lower.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
        && !matches!(
            lower.as_str(),
            "mtv.com" | "mtv.it" | "localhost" | "github.com" | "github.io" | "githubusercontent.com"
        )
        && !lower.ends_with(".mtv.com")
        && !lower.ends_with(".mtv.it")
        && !lower.ends_with(".github.com")
        && !lower.ends_with(".github.io")
        && !lower.ends_with(".githubusercontent.com")
        && !lower.ends_with(".local")
        && !lower.ends_with(".localhost")
        && !lower.ends_with(".home.arpa")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_regole_non_portano_repository_ne_mtv_e_la_pipeline_le_valida() {
        let mut profiles = Profiles::default();
        profiles
            .providers
            .insert("archive.org".into(), "archive".into());
        profiles
            .providers
            .insert("mtv.it".into(), "mtv".into());
        profiles
            .providers
            .insert("10.0.0.1".into(), "archive".into());
        profiles
            .providers
            .insert("iptv-org.github.io".into(), "archive".into());
        profiles
            .catalog
            .insert("archive".into(), vec!["\"numFound\"".into(), "\"docs\"".into()]);
        profiles
            .revisions
            .insert("esempio/sorgente".into(), "0123456789abcdef".into());
        let rules = from_profiles(&profiles);
        let bytes = serde_json::to_vec(&rules).unwrap();
        let checked = vet(&bytes).unwrap();
        assert!(checked.origins.iter().all(|origin| origin.host == "archive.org"));
        assert!(checked.catalog.iter().any(|row| row.profile == "archive"));
        assert!(!String::from_utf8(bytes).unwrap().contains("github.com"));
        profiles
            .revisions
            .insert("Stream4me/addon".into(), "fedcba9876543210".into());
        let evidence = evidence(&profiles);
        let row = evidence
            .iter()
            .find(|row| row.source == "esempio/sorgente")
            .unwrap();
        assert_eq!(row.revision, "0123456789abcdef");
        assert!(row.files.is_empty());
        let known = evidence
            .iter()
            .find(|row| row.source == "Stream4me/addon")
            .unwrap();
        assert!(known.files.iter().any(|file| file == "channels.json"));
        assert!(vet(br#"{"schema":1,"aliases":[],"catalog":[],"routes":[],"priorities":[],"resolvers":[],"origins":[{"profile":"x","host":"https://github.com/a"}]}"#).is_err());
    }

    #[test]
    fn i_driver_dichiarati_dalle_fonti_raggiungono_le_regole() {
        let mut profiles = Profiles::default();
        profiles
            .providers
            .insert("esempio.org".into(), "esempio".into());
        profiles
            .drivers
            .insert("esempio".into(), serde_json::json!({"mode": "web", "site": "esempio"}));
        profiles
            .drivers
            .insert("spazio non valido".into(), serde_json::json!({"mode": "web"}));
        let rules = from_profiles(&profiles);
        assert_eq!(rules.drivers.len(), 1);
        assert_eq!(rules.drivers[0].profile, "esempio");
        let checked = vet(&serde_json::to_vec(&rules).unwrap()).unwrap();
        assert_eq!(checked.drivers.len(), 1);
        assert!(vet(br#"{"schema":1,"aliases":[],"catalog":[],"routes":[],"priorities":[],"resolvers":[],"origins":[],"drivers":[{"profile":"spazio non valido","driver":{"mode":"web"}}]}"#).is_err());
    }

    #[test]
    fn adapters_restituisce_mappa_ordinata_host_profile() {
        let mut profiles = Profiles::default();
        profiles
            .providers
            .insert("zeta.example.org".into(), "zeta".into());
        profiles
            .providers
            .insert("alpha.example.org".into(), "alpha".into());
        let map = adapters(&profiles);
        let keys: Vec<&String> = map.keys().collect();
        assert_eq!(keys, vec!["alpha.example.org", "zeta.example.org"]);
        assert_eq!(map.get("alpha.example.org").map(String::as_str), Some("alpha"));
        assert_eq!(map.get("zeta.example.org").map(String::as_str), Some("zeta"));
    }
}
