//! Conoscenze curate a mano: nomi di profilo verificati, sostituzioni di dominio
//! e host esclusi. Il file `conoscenze.json` corregge le fonti esterne senza
//! dipendere da esse: un profilo scritto male da una fonte viene renormalizzato,
//! un dominio morto viene sostituito dal suo successore verificato.

use crate::rules::{host_allowed, token_ok};
use anyhow::{Result, bail, ensure};
use regex::Regex;
use serde::Deserialize;
use std::{collections::BTreeMap, fs, path::Path, sync::LazyLock};
use url::Url;

/// Configurazione di un canale Telegram pubblico usato per mantenere aggiornato
/// il dominio di un provider.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Canale {
    pub prefisso: String,
    pub profilo: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conoscenze {
    pub schema: u32,
    #[serde(default)]
    pub providers: BTreeMap<String, String>,
    #[serde(default)]
    pub sostituzioni: BTreeMap<String, String>,
    #[serde(default)]
    pub esclusi: Vec<String>,
    /// Adattatori profilo→driver dichiarati a mano: ancorati a un profilo già
    /// noto, il generatore li inoltra al documento delle regole del motore.
    #[serde(default)]
    pub drivers: BTreeMap<String, serde_json::Value>,
    /// Percorsi di catalogo dichiarati a mano: l'indirizzo del provider nel feed
    /// viene scritto con il percorso indicato al posto della radice, per i siti
    /// la cui home è solo un guscio riempito dal browser.
    #[serde(default)]
    pub cammini: BTreeMap<String, String>,
    /// Relè esterni per i muri di rete: template con `{url}` (percent-codificato)
    /// o `{url_raw}` (grezzo), tentati in ordine dal motore quando il sito
    /// risponde con un 403.
    #[serde(default)]
    pub relays: Vec<String>,
    /// Indirizzi curati che nessuna fonte dichiara (driver dedicati nel motore,
    /// per esempio i siti di drama asiatici): il generatore li aggiunge alla
    /// lista e le conoscenze di profilo/cammino valgono anche per loro.
    #[serde(default)]
    pub aggiunte: Vec<String>,
    /// Canali Telegram pubblici (chiave = username del canale) da cui leggere
    /// l'ultimo dominio annunciato per mantenere aggiornati lista e profili.
    #[serde(default)]
    pub canali: BTreeMap<String, Canale>,
    /// Host di player (embed) che il motore non riconosce da solo ma che il
    /// driver del profilo sa usare: viaggiano nel documento delle regole come
    /// `video_aliases` e il motore li tratta come player dichiarati.
    #[serde(default)]
    pub player: BTreeMap<String, String>,
}

impl Conoscenze {
    /// Legge il file; `None` se non esiste (le conoscenze sono opzionali).
    pub fn read(path: &Path) -> Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let value: Self = serde_json::from_slice(&bytes)?;
        value.validate()?;
        Ok(Some(value))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == 1, "Schema conoscenze non supportato");
        for (host, profile) in &self.providers {
            ensure!(host_allowed(host), "Host non valido: {host}");
            ensure!(token_ok(profile), "Profilo non valido: {profile}");
        }
        for (old, new) in &self.sostituzioni {
            ensure!(old != new, "Sostituzione identica: {old}");
            ensure!(host_allowed(old), "Host non valido: {old}");
            ensure!(host_allowed(new), "Host non valido: {new}");
        }
        for host in &self.esclusi {
            ensure!(host_allowed(host), "Host non valido: {host}");
        }
        for profile in self.drivers.keys() {
            ensure!(token_ok(profile), "Profilo del driver non valido: {profile}");
        }
        for relay in &self.relays {
            // Il documento delle regole non puo' contenere "://": i template
            // viaggiano senza schema (il motore aggiunge "https://"). Un template
            // puo' portare in coda, dopo " # ", le intestazioni da inviare al
            // relè: `"host/{url_raw} # X-Return-Format: html"`.
            let (template, headers) = match relay.split_once(" # ") {
                Some((template, headers)) => (template, Some(headers)),
                None => (relay.as_str(), None),
            };
            ensure!(
                !template.contains("://") && template.contains('.') && !template.chars().any(char::is_whitespace),
                "Relè non valido: {relay}"
            );
            if let Some(headers) = headers {
                ensure!(!headers.trim().is_empty(), "Relè senza intestazioni: {relay}");
                for pair in headers.split(';') {
                    let Some((key, value)) = pair.split_once(':') else {
                        bail!("Intestazione del relè senza due punti: {pair}");
                    };
                    let key = key.trim();
                    let value = value.trim();
                    ensure!(
                        !key.is_empty()
                            && key
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                            && !value.is_empty()
                            && !value.chars().any(|c| c == '\n' || c == '\r'),
                        "Intestazione del relè non valida: {pair}"
                    );
                }
            }
        }
        for (host, path) in &self.cammini {
            ensure!(host_allowed(host), "Host non valido: {host}");
            ensure!(
                path.starts_with('/') && !path.starts_with("//") && !path.contains('\\'),
                "Percorso del catalogo non valido: {path}"
            );
        }
        for value in &self.aggiunte {
            ensure!(
                !value.chars().any(char::is_whitespace),
                "Indirizzo aggiunto con spazi: {value}"
            );
            let Ok(url) = Url::parse(value) else {
                bail!("Indirizzo aggiunto non valido: {value}");
            };
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "Indirizzo aggiunto senza schema HTTP o senza host: {value}"
            );
        }
        static CANALE_KEY: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_]{1,64}$").unwrap());
        static CANALE_PREFISSO: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-z0-9-]{1,64}$").unwrap());
        static CANALE_PROFILO: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[a-z0-9_]{1,64}$").unwrap());
        for (chiave, cfg) in &self.canali {
            ensure!(
                CANALE_KEY.is_match(chiave),
                "Nome canale Telegram non valido: {chiave}"
            );
            ensure!(
                CANALE_PREFISSO.is_match(&cfg.prefisso),
                "Prefisso canale non valido: {}",
                cfg.prefisso
            );
            ensure!(
                CANALE_PROFILO.is_match(&cfg.profilo),
                "Profilo canale non valido: {}",
                cfg.profilo
            );
        }
        for (host, player) in &self.player {
            ensure!(host_allowed(host), "Host del player non valido: {host}");
            ensure!(token_ok(player), "Profilo del player non valido: {player}");
        }
        Ok(())
    }

    /// Host normalizzati (senza `www.`) per la ricerca in tabella.
    fn normalized(map: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        map.iter()
            .map(|(host, profile)| (host.trim_start_matches("www.").to_owned(), profile.clone()))
            .collect()
    }

    pub fn providers(&self) -> BTreeMap<String, String> {
        Self::normalized(&self.providers)
    }

    pub fn sostituzioni(&self) -> BTreeMap<String, String> {
        Self::normalized(&self.sostituzioni)
    }

    pub fn esclusi(&self) -> Vec<String> {
        self.esclusi
            .iter()
            .map(|host| host.trim_start_matches("www.").to_owned())
            .collect()
    }

    /// Player dichiarati a mano (host → profilo del player), normalizzati.
    pub fn player(&self) -> BTreeMap<String, String> {
        Self::normalized(&self.player)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accetta_un_file_minimo_e_rifiuta_scheme_sconosciuti() {
        let value: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"providers":{"a.example.org":"cb01"}}"#).unwrap();
        value.validate().unwrap();
        assert_eq!(value.providers()["a.example.org"], "cb01");
        assert!(value.sostituzioni().is_empty());
        assert!(value.esclusi().is_empty());

        let bad: Conoscenze = serde_json::from_str(r#"{"schema":2}"#).unwrap();
        assert!(bad.validate().is_err());
        assert!(serde_json::from_str::<Conoscenze>(r#"{"schema":1,"extra":true}"#).is_err());
        let host: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"providers":{"https://a.example.org":"cb01"}}"#)
                .unwrap();
        assert!(host.validate().is_err());
        let profile: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"providers":{"a.example.org":"Profilo!"}}"#)
                .unwrap();
        assert!(profile.validate().is_err());
        let same: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"sostituzioni":{"a.example.org":"a.example.org"}}"#)
                .unwrap();
        assert!(same.validate().is_err());
    }

    #[test]
    fn accetta_e_valida_i_driver_dichiarati() {
        let value: Conoscenze = serde_json::from_str(
            r#"{"schema":1,
                 "drivers":{"hd4me":{"mode":"hd4me","cache_path":"cartella/"}}}"#,
        )
        .unwrap();
        value.validate().unwrap();
        assert_eq!(value.drivers["hd4me"]["cache_path"], "cartella/");
        // Un profilo di driver scritto male viene rifiutato alla lettura.
        let bad: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"drivers":{"spazio non valido":{}}}"#).unwrap();
        assert!(bad.validate().is_err());
        // Senza il campo la struct resta minima come prima.
        let minimo: Conoscenze = serde_json::from_str(r#"{"schema":1}"#).unwrap();
        assert!(minimo.drivers.is_empty());
    }

    #[test]
    fn accetta_i_cammini_dei_siti_a_guscio() {
        let value: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"cammini":{"esempio.info":"/film"}}"#).unwrap();
        value.validate().unwrap();
        assert_eq!(value.cammini["esempio.info"], "/film");
        // Un percorso senza barra iniziale o con doppio slash viene rifiutato.
        let nudo: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"cammini":{"esempio.info":"film"}}"#).unwrap();
        assert!(nudo.validate().is_err());
        let doppio: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"cammini":{"esempio.info":"//film"}}"#).unwrap();
        assert!(doppio.validate().is_err());
        let minimo: Conoscenze = serde_json::from_str(r#"{"schema":1}"#).unwrap();
        assert!(minimo.cammini.is_empty());
    }

    #[test]
    fn normalizza_il_prefisso_www() {
        let value: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"providers":{"www.a.example.org":"cb01"},
                 "sostituzioni":{"www.morto.example":"vivo.example"},
                 "esclusi":["www.parcheggiato.example"]}"#,
        )
        .unwrap();
        assert_eq!(value.providers()["a.example.org"], "cb01");
        assert_eq!(value.sostituzioni()["morto.example"], "vivo.example");
        assert_eq!(value.esclusi(), vec!["parcheggiato.example"]);
    }

    #[test]
    fn accetta_le_indirizzi_aggiunti_e_rifiuta_quegli_sbagliati() {
        let value: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"aggiunte":["https://kissneo.co","https://myasiantv.com.bz"]}"#,
        )
        .unwrap();
        value.validate().unwrap();
        assert_eq!(value.aggiunte.len(), 2);
        // Senza schema, con spazi o con uno schema non HTTP vengono rifiutati.
        let nudo: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"aggiunte":["kissneo.co"]}"#).unwrap();
        assert!(nudo.validate().is_err());
        let spazi: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"aggiunte":["https://a.example b"]}"#).unwrap();
        assert!(spazi.validate().is_err());
        let ftp: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"aggiunte":["ftp://a.example"]}"#).unwrap();
        assert!(ftp.validate().is_err());
        // Senza il campo la struct resta minima come prima.
        let minimo: Conoscenze = serde_json::from_str(r#"{"schema":1}"#).unwrap();
        assert!(minimo.aggiunte.is_empty());
    }

    #[test]
    fn legge_il_file_assente_senza_errore() {
        let missing = Path::new("conoscenze-assente.json");
        assert!(Conoscenze::read(missing).unwrap().is_none());
    }

    #[test]
    fn accetta_canali_telegram_validi_e_rifiuta_campi_non_validi() {
        let ok: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"canali":{"Streaming_community_sito":{"prefisso":"streamingcommunityz","profilo":"streamingcommunity"}}}"#,
        )
        .unwrap();
        ok.validate().unwrap();
        assert_eq!(ok.canali["Streaming_community_sito"].prefisso, "streamingcommunityz");
        assert_eq!(ok.canali["Streaming_community_sito"].profilo, "streamingcommunity");

        let bad_prefisso: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"canali":{"Streaming_community_sito":{"prefisso":"streaming_community","profilo":"streamingcommunity"}}}"#,
        )
        .unwrap();
        assert!(bad_prefisso.validate().is_err());

        let bad_profilo: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"canali":{"Streaming_community_sito":{"prefisso":"streamingcommunityz","profilo":"streaming-community"}}}"#,
        )
        .unwrap();
        assert!(bad_profilo.validate().is_err());

        let bad_key: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"canali":{"Streaming.community":{"prefisso":"streamingcommunityz","profilo":"streamingcommunity"}}}"#,
        )
        .unwrap();
        assert!(bad_key.validate().is_err());
    }

    #[test]
    fn accetta_i_player_dichiarati_e_rifiuta_host_o_profili_non_validi() {
        let ok: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"player":{"vixcloud.co":"vixcloud"}}"#,
        )
        .unwrap();
        ok.validate().unwrap();
        assert_eq!(ok.player()["vixcloud.co"], "vixcloud");

        let bad_host: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"player":{"https://a.example":"vixcloud"}}"#)
                .unwrap();
        assert!(bad_host.validate().is_err());

        let bad_player: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"player":{"a.example":"Player!"}}"#).unwrap();
        assert!(bad_player.validate().is_err());

        // Senza il campo la struct resta minima come prima.
        let minimo: Conoscenze = serde_json::from_str(r#"{"schema":1}"#).unwrap();
        assert!(minimo.player().is_empty());
    }

    #[test]
    fn accetta_i_rele_con_intestazioni_e_rifiuta_quelli_sbagliati() {
        // Un relè semplice (senza intestazioni) resta valido come prima.
        let semplice: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"relays":["api.allorigins.win/raw?url={url}"]}"#)
                .unwrap();
        semplice.validate().unwrap();
        // Un relè con il blocco intestazioni dopo " # " è valido.
        let con_teste: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"relays":["r.jina.ai/{url_raw} # X-Return-Format: html"]}"#,
        )
        .unwrap();
        con_teste.validate().unwrap();
        // Più intestazioni separate da ";".
        let multiple: Conoscenze = serde_json::from_str(
            r#"{"schema":1,"relays":["r.jina.ai/{url_raw} # X-Return-Format: html; X-Other: 1"]}"#,
        )
        .unwrap();
        multiple.validate().unwrap();
        // Senza due punti, con valore vuoto o con uno schema nel template sono
        // rifiutati.
        let senza_due_punti: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"relays":["r.jina.ai/{url_raw} # X-Format"]}"#)
                .unwrap();
        assert!(senza_due_punti.validate().is_err());
        let valore_vuoto: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"relays":["r.jina.ai/{url_raw} # X-Format: "]}"#)
                .unwrap();
        assert!(valore_vuoto.validate().is_err());
        let con_scheme: Conoscenze =
            serde_json::from_str(r#"{"schema":1,"relays":["https://r.jina.ai/{url_raw}"]}"#)
                .unwrap();
        assert!(con_scheme.validate().is_err());
        // Senza il campo la struct resta minima come prima.
        let minimo: Conoscenze = serde_json::from_str(r#"{"schema":1}"#).unwrap();
        assert!(minimo.relays.is_empty());
    }
}