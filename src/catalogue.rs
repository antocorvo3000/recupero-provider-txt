use crate::{Addresses, address, page, rules, sources::Profiles};
use reqwest::{
    StatusCode,
    blocking::Client,
    header::{ACCEPT, LOCATION},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs},
    thread,
    time::Duration,
};
use url::Url;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Redirect {
    pub target: String,
    pub decision: &'static str,
}

pub type History = BTreeMap<String, Observation>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Observation {
    pub target: String,
    pub decision: String,
}

#[derive(Debug)]
enum Probe {
    Direct,
    Unavailable,
    Redirect(Redirect),
}

struct Sample {
    status: StatusCode,
    location: Option<String>,
    body: String,
}

enum Fetch {
    Temporary,
    Definitive(&'static str),
    Reply(Sample),
}

pub fn dns_class(error: &std::io::Error) -> &'static str {
    let detail = error.to_string().to_ascii_lowercase();
    if error.kind() == std::io::ErrorKind::TimedOut || detail.contains("timed out") {
        return "temporaneo";
    }
    if matches!(error.raw_os_error(), Some(11001))
        || detail.contains("no such host")
        || detail.contains("name or service not known")
    {
        return "dns";
    }
    if matches!(error.raw_os_error(), Some(11004))
        || detail.contains("no address associated with hostname")
    {
        return "dns_senza_indirizzi";
    }
    if matches!(error.raw_os_error(), Some(11002)) {
        return "temporaneo";
    }
    "temporaneo"
}

fn domain(url: &Url) -> Option<&str> {
    Some(url.domain()?.trim_start_matches("www."))
}

fn family(name: &str) -> &str {
    rules::family_name(name)
}

fn label(host: &str) -> Option<String> {
    let (label, suffix) = host.split_once('.')?;
    if let Some((group, tail)) = suffix.split_once('.') {
        return (group == "direttecommunity" && !tail.contains('.')).then(|| group.to_owned());
    }
    let label = label.replace('-', "");
    (label.len() >= 4).then_some(label)
}

fn compatible(source: &Url, target: &Url, profiles: &Profiles) -> bool {
    let (Some(a), Some(b)) = (domain(source), domain(target)) else {
        return false;
    };
    if target.scheme() != "https" || target.port().is_some() || address(target.as_str()).is_none() {
        return false;
    }
    if a == b {
        return true;
    }
    let declared_a = profiles.providers.get(a);
    let declared_b = profiles.providers.get(b);
    if let (Some(a), Some(b)) = (declared_a, declared_b) {
        return family(a) == family(b);
    }
    if source.path().ends_with("/manifest.json")
        || source.path().ends_with(".m3u8")
        || source.path().ends_with(".m3u")
    {
        return false;
    }
    declared_a.is_some()
        && label(a)
            .zip(label(b))
            .is_some_and(|(a, b)| family(&a) == family(&b))
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 0, 0 | 2)
                    | (192, 88, 99)
                    | (192, 168, _)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return public_ip(IpAddr::V4(ip));
            }
            let [a, b, ..] = ip.segments();
            a & 0xe000 == 0x2000
                && !matches!(
                    (a, b),
                    (0x2001, 0x0db8) | (0x2001, 0x0000..=0x01ff) | (0x2002, _)
                )
        }
    }
}

fn markers_for(profiles: &Profiles, source: &Url) -> Vec<String> {
    let Some(host) = domain(source) else {
        return Vec::new();
    };
    let Some(profile) = profiles.providers.get(host) else {
        return Vec::new();
    };
    if let Some(markers) = profiles.catalog.get(profile).filter(|markers| !markers.is_empty()) {
        return markers.clone();
    }
    let family_name = family(profile);
    profiles
        .catalog
        .get(family_name)
        .cloned()
        .filter(|markers| !markers.is_empty())
        .unwrap_or_else(|| {
            page::builtin_markers(family_name)
                .iter()
                .map(|marker| (*marker).to_owned())
                .collect()
        })
}

fn doh_public_ipv4(body: &str) -> Vec<Ipv4Addr> {
    let Ok(reply) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    if reply
        .get("Status")
        .is_some_and(|status| status.as_u64() != Some(0))
    {
        return Vec::new();
    }
    let Some(answers) = reply["Answer"].as_array() else {
        return Vec::new();
    };
    answers
        .iter()
        .filter(|answer| {
            answer
                .get("type")
                .is_none_or(|kind| kind.as_u64() == Some(1))
        })
        .filter_map(|answer| answer["data"].as_str()?.parse::<Ipv4Addr>().ok())
        .filter(|ip| public_ip(IpAddr::V4(*ip)))
        .collect()
}

fn doh_addrs(host: &str, port: u16) -> Vec<SocketAddr> {
    let Ok(client) = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Vec::new();
    };
    for endpoint in [
        "https://cloudflare-dns.com/dns-query",
        "https://dns.google/resolve",
    ] {
        let Ok(response) = client
            .get(endpoint)
            .query(&[("name", host), ("type", "A")])
            .header(ACCEPT, "application/dns-json")
            .send()
        else {
            continue;
        };
        if response.status().is_success()
            && let Ok(body) = response.text()
        {
            let ips = doh_public_ipv4(&body);
            if !ips.is_empty() {
                return ips
                    .into_iter()
                    .map(|ip| SocketAddr::from((ip, port)))
                    .collect();
            }
        }
    }
    Vec::new()
}

fn sample(url: &Url) -> Fetch {
    let Some(host) = url.domain() else {
        return Fetch::Definitive("rete_privata");
    };
    let Some(port) = url.port_or_known_default() else {
        return Fetch::Definitive("rete_privata");
    };
    let (mut addrs, dns_error) = match (host, port).to_socket_addrs() {
        Ok(addresses) => (
            addresses
                .filter(|addr| public_ip(addr.ip()))
                .collect::<Vec<_>>(),
            None,
        ),
        Err(error) => (Vec::new(), Some(error)),
    };
    if addrs.is_empty() {
        addrs = doh_addrs(host, port);
    }
    if addrs.is_empty() {
        return match dns_error.as_ref().map(dns_class) {
            Some("temporaneo") => Fetch::Temporary,
            Some(decision) => Fetch::Definitive(decision),
            None => Fetch::Definitive("rete_privata"),
        };
    }
    let Ok(client) = Client::builder()
        .user_agent("recupero-provider-txt/0.1")
        .no_proxy()
        .redirect(Policy::none())
        .resolve_to_addrs(host, &addrs)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .build()
    else {
        return Fetch::Temporary;
    };
    let Ok(response) = client.get(url.clone()).send() else {
        return Fetch::Temporary;
    };
    let status = response.status();
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .text()
        .unwrap_or_default()
        .chars()
        .take(32 * 1024)
        .collect();
    Fetch::Reply(Sample {
        status,
        location,
        body,
    })
}

fn inspect(
    source: Url,
    profiles: &Profiles,
    request: impl Fn(&Url) -> Fetch,
) -> Probe {
    let markers = markers_for(profiles, &source);
    let mut current = source.clone();
    let mut seen = BTreeSet::from([source.clone()]);
    for _ in 0..5 {
        match request(&current) {
            Fetch::Temporary => return Probe::Unavailable,
            Fetch::Definitive(decision) => {
                return Probe::Redirect(Redirect {
                    target: current.to_string(),
                    decision,
                });
            }
            Fetch::Reply(sample) => {
                let status = sample.status;
                if status.is_success() || matches!(status.as_u16(), 401 | 403 | 429 | 451) {
                    return finish(source, current, &sample.body, status.as_u16(), &markers);
                }
                if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                    return Probe::Unavailable;
                }
                let Some(target) = sample.location.and_then(|raw| current.join(&raw).ok()) else {
                    return Probe::Unavailable;
                };
                if !compatible(&source, &target, profiles) {
                    return Probe::Redirect(Redirect {
                        target: target.origin().ascii_serialization(),
                        decision: "origine_estranea",
                    });
                }
                if !seen.insert(target.clone()) {
                    return Probe::Redirect(Redirect {
                        target: target.origin().ascii_serialization(),
                        decision: "ciclo",
                    });
                }
                current = target;
            }
        }
    }
    Probe::Redirect(Redirect {
        target: current.origin().ascii_serialization(),
        decision: "troppi_passaggi",
    })
}

fn finish(source: Url, current: Url, body: &str, status: u16, markers: &[String]) -> Probe {
    let kind = page::page_kind(status, body);
    if current == source {
        if kind == page::PageKind::Document && (markers.is_empty() || page::catalog_matches(body, markers))
        {
            return Probe::Direct;
        }
        return Probe::Redirect(Redirect {
            target: current.to_string(),
            decision: page::decision_name(kind),
        });
    }
    let same_catalogue = (source.path() == "/" && current.path() == "/")
        || (source.path() != "/"
            && source.path().trim_end_matches('/') == current.path().trim_end_matches('/'));
    let confirmed = page::catalog_matches(body, markers);
    let decision = if confirmed && same_catalogue {
        "sostituito"
    } else if confirmed {
        "percorso_diverso"
    } else if kind == page::PageKind::Document {
        "http_generico"
    } else {
        page::decision_name(kind)
    };
    Probe::Redirect(Redirect {
        target: current.to_string(),
        decision,
    })
}

pub fn refresh(
    urls: Addresses,
    profiles: &mut Profiles,
    previous: History,
) -> (Addresses, History) {
    let input: Vec<_> = urls.iter().collect();
    let probes = thread::scope(|scope| {
        let profiles = &*profiles;
        let jobs: Vec<_> = (0..12)
            .map(|offset| {
                let input = &input;
                scope.spawn(move || {
                    input
                        .iter()
                        .skip(offset)
                        .step_by(12)
                        .map(|value| {
                            let result = Url::parse(value)
                                .ok()
                                .map_or(Probe::Unavailable, |url| inspect(url, profiles, sample));
                            ((*value).clone(), result)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        jobs.into_iter()
            .flat_map(|job| job.join().expect("Verifica redirect interrotta"))
            .collect::<Vec<_>>()
    });
    replace(probes, profiles, previous)
}

fn replace(
    probes: Vec<(String, Probe)>,
    profiles: &mut Profiles,
    previous: History,
) -> (Addresses, History) {
    let mut output = Addresses::new();
    let mut history = previous.clone();
    let mut active = BTreeSet::new();
    for (origin, probe) in probes {
        active.insert(origin.clone());
        let observation = match probe {
            Probe::Direct => None,
            Probe::Unavailable => previous.get(&origin).cloned(),
            Probe::Redirect(row) => Some(Observation {
                target: row.target,
                decision: row.decision.to_owned(),
            }),
        };
        let target = observation.as_ref().and_then(|row| {
            if row.decision != "sostituito" {
                return None;
            }
            let from = Url::parse(&origin).ok()?;
            let to = Url::parse(&row.target).ok()?;
            if !compatible(&from, &to, profiles) {
                return None;
            }
            let (a, b) = (domain(&from)?, domain(&to)?);
            if let Some(profile) = profiles.providers.get(a).cloned() {
                profiles.providers.entry(b.to_owned()).or_insert(profile);
            }
            if let Some(candidates) = profiles.candidates.get(a).cloned() {
                let current = profiles.candidates.entry(b.to_owned()).or_default();
                for candidate in candidates {
                    if !current.contains(&candidate) {
                        current.push(candidate);
                    }
                }
            }
            Some(row.target.clone())
        });
        output.insert(target.unwrap_or_else(|| origin.clone()));
        if let Some(observation) = observation {
            history.insert(origin, observation);
        } else {
            history.remove(&origin);
        }
    }
    if history.len() > crate::MAX_URLS * 3 {
        let remove: Vec<_> = history
            .keys()
            .filter(|url| !active.contains(*url))
            .take(history.len() - crate::MAX_URLS * 3)
            .cloned()
            .collect();
        for url in remove {
            history.remove(&url);
        }
    }
    (output, history)
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct LiveEntry {
    pub url: String,
    pub profile: &'static str,
}

pub fn summarize(history: &History) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in history.values() {
        if row.decision != "sostituito" {
            *counts.entry(row.decision.clone()).or_default() += 1;
        }
    }
    counts
}

pub fn split_live(urls: Addresses, profiles: &Profiles) -> (Addresses, Vec<LiveEntry>) {
    let mut vod = Addresses::new();
    let mut live = Vec::new();
    for value in urls {
        let profile = Url::parse(&value).ok().and_then(|url| {
            let host = domain(&url)?;
            let declared = profiles.providers.get(host).map(String::as_str);
            let name = label(host)?;
            match (declared.map(family), family(&name)) {
                (Some("daddylive"), _) | (_, "daddylive") => Some("schedule_json"),
                (_, "calciostreaming") if name == "direttecommunity" => Some("events_json"),
                (Some("calciostreaming"), _) | (_, "calciostreaming") => Some("events_html"),
                _ => None,
            }
        });
        if let Some(profile) = profile {
            live.push(LiveEntry {
                url: value,
                profile,
            });
        } else {
            vod.insert(value);
        }
    }
    (vod, live)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_and_records_only_a_verified_catalogue_migration() {
        let from = Url::parse("https://guardaserietv.org/").unwrap();
        let mut profiles = Profiles::default();
        profiles
            .providers
            .insert("guardaserietv.org".into(), "guardaseriecam".into());
        profiles.catalog.insert(
            "guardaseriecam".into(),
            vec!["catalogo-locale".into()],
        );
        let probe = inspect(from.clone(), &profiles, |url| {
            if url == &from {
                Fetch::Reply(Sample {
                    status: StatusCode::MOVED_PERMANENTLY,
                    location: Some("https://guardaseriex.net/".into()),
                    body: String::new(),
                })
            } else {
                Fetch::Reply(Sample {
                    status: StatusCode::OK,
                    location: None,
                    body: "catalogo-locale".into(),
                })
            }
        });
        let (urls, history) = replace(
            vec![(from.to_string(), probe)],
            &mut profiles,
            History::new(),
        );
        assert_eq!(urls, Addresses::from(["https://guardaseriex.net/".into()]));
        assert_eq!(history[from.as_str()].decision, "sostituito");
        assert_eq!(profiles.providers["guardaseriex.net"], "guardaseriecam");
        let probe = inspect(from.clone(), &profiles, |_| {
            Fetch::Reply(Sample {
                status: StatusCode::FOUND,
                location: Some("https://survey.example.net/".into()),
                body: String::new(),
            })
        });
        assert!(matches!(
            probe,
            Probe::Redirect(Redirect {
                decision: "origine_estranea",
                ..
            })
        ));
        let generic = inspect(from.clone(), &profiles, |url| {
            if url == &from {
                Fetch::Reply(Sample {
                    status: StatusCode::MOVED_PERMANENTLY,
                    location: Some("https://guardaseriex.net/".into()),
                    body: String::new(),
                })
            } else {
                Fetch::Reply(Sample {
                    status: StatusCode::OK,
                    location: None,
                    body: "<html><title>Home</title></html>".into(),
                })
            }
        });
        assert!(matches!(
            generic,
            Probe::Redirect(Redirect {
                decision: "http_generico",
                ..
            })
        ));
        let parked = inspect(from, &profiles, |_| {
            Fetch::Reply(Sample {
                status: StatusCode::OK,
                location: None,
                body: "<html>buy this domain</html>".into(),
            })
        });
        assert!(matches!(
            parked,
            Probe::Redirect(Redirect {
                decision: "parking",
                ..
            })
        ));
        let (kept, history) = replace(
            vec![(
                "https://guardaserietv.org/".into(),
                Probe::Unavailable,
            )],
            &mut profiles,
            history,
        );
        assert_eq!(
            kept,
            Addresses::from(["https://guardaseriex.net/".into()])
        );
        assert_eq!(history["https://guardaserietv.org/"].decision, "sostituito");
    }

    #[test]
    fn doh_keeps_only_public_ipv4_answers() {
        let body = r#"{
            "Status": 0,
            "Answer": [
                {"type": 5, "data": "alias.example."},
                {"type": 1, "data": "8.8.8.8"},
                {"type": 1, "data": "10.1.2.3"},
                {"type": 1, "data": "127.0.0.1"},
                {"type": 1, "data": "169.254.1.1"},
                {"type": 28, "data": "2606:4700:4700::1111"},
                {"type": 16, "data": "9.9.9.9"},
                {"type": 1, "data": "not-an-address"},
                {"type": 1},
                {"type": 1, "data": "1.1.1.1"}
            ]
        }"#;
        assert_eq!(
            doh_public_ipv4(body),
            [Ipv4Addr::new(8, 8, 8, 8), Ipv4Addr::new(1, 1, 1, 1)]
        );
    }

    #[test]
    fn doh_ignores_failed_or_unusable_answers() {
        for body in [
            "not JSON",
            r#"{"Status":0}"#,
            r#"{"Status":0,"Answer":[{"type":1,"data":"192.168.1.1"}]}"#,
            r#"{"Status":3,"Answer":[{"type":1,"data":"8.8.8.8"}]}"#,
        ] {
            assert!(doh_public_ipv4(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn dns_tiene_distinti_nxdomain_timeout_e_reti_private() {
        assert_eq!(
            dns_class(&std::io::Error::from_raw_os_error(11001)),
            "dns"
        );
        assert_eq!(
            dns_class(&std::io::Error::from_raw_os_error(11004)),
            "dns_senza_indirizzi"
        );
        assert_eq!(
            dns_class(&std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out")),
            "temporaneo"
        );
        assert!(!public_ip("10.1.2.3".parse().unwrap()));
        assert!(!public_ip("2001:db8::1".parse().unwrap()));
        let counts = summarize(&History::from([(
            "https://origine.example/".into(),
            Observation {
                target: "https://origine.example/".into(),
                decision: "http_403".into(),
            },
        )]));
        assert_eq!(counts["http_403"], 1);
    }

    #[test]
    fn live_catalogues_leave_the_vod_feed() {
        let (vod, live) = split_live(
            Addresses::from([
                "https://daddylive.org/".into(),
                "https://a.direttecommunity.net/".into(),
                "https://calciostreaming.org/".into(),
                "https://archive.org/".into(),
            ]),
            &Profiles::default(),
        );
        assert_eq!(vod, Addresses::from(["https://archive.org/".into()]));
        assert_eq!(
            live.iter().map(|row| row.profile).collect::<Vec<_>>(),
            ["events_json", "events_html", "schedule_json"]
        );
    }

    #[test]
    fn family_delegates_to_rules_family_name() {
        assert_eq!(family("cineblog001"), "cb01");
        assert_eq!(family("filmsenzalimit"), "filmsenzalimiti");
        assert_eq!(family("eurostream"), "eurostreaming");
        assert_eq!(family("eurostreamings"), "eurostreaming");
        assert_eq!(family("altaregistrazione"), "altadefinizionecommunity");
        assert_eq!(family("guardaserie_kotlin"), "guardaserie");
        assert_eq!(family("sito-sconosciuto"), "sito-sconosciuto");
    }
}
