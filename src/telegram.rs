//! Lettura dell'ultimo dominio annunciato da un canale Telegram pubblico (`t.me/s/<canale>`).

use anyhow::{Context, Result, ensure};
use regex::Regex;
use reqwest::blocking::Client;
use std::{io::Read, sync::LazyLock, time::Duration};

const MAX_PAGE_BYTES: u64 = 2 * 1024 * 1024;
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn channel_name_ok(canale: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_]{1,64}$").unwrap());
    RE.is_match(canale)
}

fn valid_host(host: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[a-z0-9-]+\.[a-z]{2,10}$").unwrap());
    RE.is_match(host)
}

/// Estrae l'ultimo dominio annunciato con `Nuovo:` dall'HTML di `t.me/s/<canale>`,
/// de-oscurando `[.]` -> `.` e verificando che inizi con `prefisso`.
pub(crate) fn estrai_dominio(html: &str, prefisso: &str) -> Result<String> {
    static INIZIO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<div\s+class="tgme_widget_message_text[^"]*"[^>]*>"#).unwrap()
    });
    static CHIUSURA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</div>").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    static NUOVO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\bNuovo\s*:\s*(?:https?://)?([a-z0-9-]+(?:\[\.\]|\.)[a-z]{2,10})\b")
            .unwrap()
    });

    // Il testo del messaggio può contenere `<div>` annidati (citazioni): si
    // scansone gli `<div>` di apertura e il testo di ogni blocco termina alla
    // chiusura che riporta i `<div>` aperti alla parità di partenza, così la
    // citazione interna non taglia il messaggio.
    static QUALSIASI_DIV: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?is)<div\b").unwrap());
    let mut corpus: Vec<String> = Vec::new();
    for start in INIZIO.find_iter(html) {
        let mut end = html.len();
        let mut depth = 1usize;
        let mut read = 0usize;
        for close in CHIUSURA.find_iter(&html[start.end()..]) {
            read += 1;
            let opens = QUALSIASI_DIV.find_iter(&html[start.end()..start.end() + close.start()]).count();
            depth = 1 + opens.saturating_sub(read);
            if depth == 0 {
                end = start.end() + close.start();
                break;
            }
        }
        corpus.push(html[start.end()..end].to_owned());
    }
    if corpus.is_empty() {
        corpus.push(html.to_owned());
    }

    let mut last_host: Option<String> = None;
    for chunk in &corpus {
        let plain = TAG.replace_all(chunk, " ").replace("[.]", ".");
        for cap in NUOVO.captures_iter(&plain) {
            last_host = Some(cap[1].to_ascii_lowercase());
        }
    }

    let host = last_host.context("Nessun dominio valido trovato dopo 'Nuovo:'")?;
    ensure!(
        host.starts_with(prefisso),
        "Il dominio '{host}' non inizia con '{prefisso}'"
    );
    ensure!(valid_host(&host), "Dominio non valido estratto: '{host}'");
    Ok(host)
}

/// Scarica la preview pubblica `https://t.me/s/{canale}` e restituisce l'ultimo
/// dominio valido annunciato dopo `Nuovo:`.
pub fn dominio(canale: &str, prefisso: &str) -> Result<String> {
    ensure!(channel_name_ok(canale), "Nome canale Telegram non valido: {canale}");
    let client = Client::builder()
        .user_agent(BROWSER_UA)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .https_only(true)
        .build()?;
    let url = format!("https://t.me/s/{canale}");
    let response = client
        .get(&url)
        .send()
        .with_context(|| format!("Richiesta a {url} fallita"))?
        .error_for_status()
        .with_context(|| format!("Risposta HTTP non valida da {url}"))?;
    let mut bytes = Vec::new();
    response
        .take(MAX_PAGE_BYTES)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Lettura della pagina {url} fallita"))?;
    let html = String::from_utf8_lossy(&bytes);
    estrai_dominio(&html, prefisso)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estrae_ultimo_nuovo_de_oscurando_punto() {
        let html = r#"
<div class="tgme_widget_message_text js-message_text" dir="auto">
  <b>Dominio Aggiornato</b><br/>
  • <s>streamingcommunityz[.]tours</s><br/>
  <b>Nuovo:</b><br/><code>streamingcommunityz[.]technology</code>
</div>
<div class="tgme_widget_message_text js-message_text" dir="auto">
  <b>Dominio Aggiornato</b> (01/01/2027)<br/>
  • <s>streamingcommunityz[.]technology</s><br/>
  <b>Nuovo:</b><br/><code>streamingcommunityz[.]rentals</code>
</div>
"#;
        let host = estrai_dominio(html, "streamingcommunityz").unwrap();
        assert_eq!(host, "streamingcommunityz.rentals");
    }

    #[test]
    fn il_testo_con_div_annidati_non_taglia_il_messaggio() {
        let html = r#"
<div class="tgme_widget_message_text js-message_text" dir="auto">
  <b>Nuovo:</b><br/><code>streamingcommunityz[.]rentals</code>
  <div class="tgme_widget_message_text_quote">citazione <br/>Nuovo: streamingcommunityz[.]tours</div>
</div>
<div class="tgme_widget_message_text js-message_text" dir="auto">
  <b>Nuovo:</b><br/><code>streamingcommunityz[.]services</code>
</div>
"#;
        let host = estrai_dominio(html, "streamingcommunityz").unwrap();
        assert_eq!(host, "streamingcommunityz.services");
    }

    #[test]
    fn rifiuta_prefisso_errato_o_nuovo_assente() {
        let wrong_prefix = r#"<div class="tgme_widget_message_text">Nuovo: altrodominio.org</div>"#;
        assert!(estrai_dominio(wrong_prefix, "streamingcommunityz").is_err());

        let no_nuovo = r#"<div class="tgme_widget_message_text">Bloccato: streamingcommunityz[.]tours</div>"#;
        assert!(estrai_dominio(no_nuovo, "streamingcommunityz").is_err());
    }
}
