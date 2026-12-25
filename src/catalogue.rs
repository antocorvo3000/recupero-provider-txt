use crate::{Addresses, address, sources::Profiles};
use reqwest::{StatusCode, blocking::Client, header::LOCATION, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, ToSocketAddrs},
    thread,
    time::Duration,
};
use url::Url;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Redirect {
    pub target: String,
    pub decision: &'static str,
}

type History = BTreeMap<String, Observation>;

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

fn domain(url: &Url) -> Option<&str> {
    Some(url.domain()?.trim_start_matches("www."))
}

fn family(name: &str) -> &str {
    match name {
        "altadefinizione_kotlin" | "altadefinizionex" | "altadefinizioneclick" => "altadefinizione",
        "guardaseriex" | "guardaserietv" | "guardaseriecam" | "guardaserieicu"
        | "guardaserie_dle" => "guardaserie",
        "streamingcommunityz" => "streamingcommunity",
        "ilgeniodellostreaming_cam" => "ilgeniodellostreaming",
        "tantifilmz" | "tantifilm_kotlin" => "tantifilm",
        "cb01one" | "cb01uno" | "cb01official" | "cineblog01" => "cb01",
        "dlhd" => "daddylive",
        "direttecommunity" | "calcio_html" | "guardacalcio" => "calciostreaming",
        other => other,
    }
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

fn head(url: &Url) -> Option<(StatusCode, Option<String>)> {
    let host = url.domain()?;
    let port = url.port_or_known_default()?;
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .ok()?
        .filter(|addr| public_ip(addr.ip()))
        .collect();
    if addrs.is_empty() {
        return None;
    }
    let client = Client::builder()
        .user_agent("recupero-provider-txt/0.1")
        .no_proxy()
        .redirect(Policy::none())
        .resolve_to_addrs(host, &addrs)
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(6))
        .build()
        .ok()?;
    let response = client.head(url.clone()).send().ok()?;
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    Some((response.status(), location))
}

fn inspect(
    source: Url,
    profiles: &Profiles,
    request: impl Fn(&Url) -> Option<(StatusCode, Option<String>)>,
) -> Probe {
    let mut current = source.clone();
    let mut seen = BTreeSet::from([source.clone()]);
    for _ in 0..5 {
        let Some((status, location)) = request(&current) else {
            return Probe::Unavailable;
        };
        if status.is_success() {
            if current == source {
                return Probe::Direct;
            }
            let same_catalogue = (source.path() == "/" && current.path() == "/")
                || (source.path() != "/"
                    && source.path().trim_end_matches('/') == current.path().trim_end_matches('/'));
            return Probe::Redirect(Redirect {
                target: current.into(),
                decision: if same_catalogue {
                    "sostituito"
                } else {
                    "percorso_diverso"
                },
            });
        }
        if !matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Probe::Unavailable;
        }
        let Some(target) = location.and_then(|raw| current.join(&raw).ok()) else {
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
    Probe::Redirect(Redirect {
        target: current.origin().ascii_serialization(),
        decision: "troppi_passaggi",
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
                                .map_or(Probe::Unavailable, |url| inspect(url, profiles, head));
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
        let probe = inspect(from.clone(), &profiles, |url| {
            if url == &from {
                Some((
                    StatusCode::MOVED_PERMANENTLY,
                    Some("https://guardaseriex.net/".into()),
                ))
            } else {
                Some((StatusCode::OK, None))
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
            Some((
                StatusCode::FOUND,
                Some("https://survey.example.net/".into()),
            ))
        });
        assert!(matches!(
            probe,
            Probe::Redirect(Redirect {
                decision: "origine_estranea",
                ..
            })
        ));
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
}
