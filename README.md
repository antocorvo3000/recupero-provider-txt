# Recupero provider TXT

Il generatore Rust legge i metadati dei progetti e le liste pubblicate in `fonti.json`. Ricava gli indirizzi dichiarati dei provider e li scrive in `provider.txt`. Il TXT è UTF-8 senza BOM, ha un URL HTTP(S) per riga ed elimina i duplicati esatti dopo la normalizzazione. Mantiene i percorsi dichiarati, per esempio quelli di una playlist o di un manifesto. La7, RaiPlay e Mediaset sono esclusi.

Lo snapshot conserva gli ultimi indirizzi validi di ciascuna fonte e li riusa se quella fonte smette di rispondere o di pubblicare dati leggibili. Togliendo una fonte da `fonti.json` si toglie anche il suo contributo alla prossima generazione riuscita. Il registro di esecuzione mostra il numero di indirizzi per fonte e riporta gli eventuali errori di lettura. Gli indirizzi nel TXT indicano ciò che le fonti pubblicano. La raggiungibilità, la ricerca per titolo e la riproduzione si verificano nel motore che usa la lista.

## Aggiornamento

GitHub Actions esegue il generatore ogni sei ore e permette di avviarlo a mano dalla scheda **Actions → Aggiorna lista provider → Run workflow**. Salva nel repository privato soltanto gli aggiornamenti di `provider.txt` e `snapshot.json`. Per aggiornare in locale dalla cartella del repository servono Git e Rust.

```sh
cargo test --locked
cargo run --locked
```

## Uso nel motore

Apri `provider.txt` su GitHub con il tuo account e scaricalo. Nell'app puoi incollare le righe in **I miei provider**. Il motore desktop accetta il TXT come file di input. Per scaricare la versione più recente su Windows con una sessione GitHub CLI già autenticata, puoi usare PowerShell.

```powershell
$righe = gh api -H 'Accept: application/vnd.github.raw+json' 'repos/antocorvo3000/recupero-provider-txt/contents/provider.txt'
if ($LASTEXITCODE -ne 0) { throw 'Download da GitHub fallito' }
$file = Join-Path (Get-Location) 'provider.txt'
[System.IO.File]::WriteAllLines($file, [string[]]$righe, [System.Text.UTF8Encoding]::new($false))
```

Il menu **Lista automatica** dell'app attuale effettua un download senza autenticazione. Il file è privato e richiede un account autorizzato per il download via GitHub.
