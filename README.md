# Recupero provider TXT

Il generatore Rust legge i metadati dei progetti e le liste pubblicate in `fonti.json`. Ricava gli indirizzi dichiarati dei provider e li scrive in `provider.txt`. Il TXT è UTF-8 senza BOM, con un URL HTTP(S) per riga, separatori CRLF e nessuna riga vuota finale. Gli URL alla radice vengono scritti senza la barra finale. Mantiene i percorsi dichiarati, per esempio quelli di una playlist o di un manifesto, ed elimina i duplicati. La7, RaiPlay e Mediaset sono esclusi.

Lo snapshot conserva gli ultimi indirizzi validi di ciascuna fonte e li riusa se quella fonte smette di rispondere o di pubblicare dati leggibili. Togliendo una fonte da `fonti.json` si toglie anche il suo contributo alla prossima generazione riuscita. Il registro di esecuzione mostra il numero di indirizzi per fonte e riporta gli eventuali errori di lettura. Gli indirizzi nel TXT indicano ciò che le fonti pubblicano. La raggiungibilità, la ricerca per titolo e la riproduzione si verificano nel motore che usa la lista.

Il generatore pubblica `provider.txt` per film e serie, `provider-live.json` per le dirette sportive, `provider-redirects.json` per le migrazioni osservate e `provider-rules.json` per alias, cataloghi, rotte, priorità e resolver. Le prove e le revisioni restano in `storico/`, fuori dai file letti dall'app. Una migrazione HTTPS viene salvata solo se la destinazione appartiene alla stessa famiglia, conserva il percorso e il corpo conferma i marcatori del profilo. MTV, inclusi `mtv.com` e `mtv.it`, è escluso. Il catalogo live associa ogni URL a un adattatore e viene letto dalla schermata eventi. Un indirizzo sostituisce il precedente quando la destinazione HTTPS risponde e appartiene alla stessa famiglia. I redirect estranei, i cicli e i cambi di percorso non confermati restano nel registro.

## Aggiornamento

GitHub Actions esegue il generatore ogni sei ore e permette di avviarlo a mano dalla scheda **Actions → Aggiorna lista provider → Run workflow**. Salva gli aggiornamenti della lista, dello snapshot e degli indici nel repository. Per aggiornare in locale dalla cartella del repository servono Git e Rust.

```sh
cargo test --locked
cargo run --locked
```

## Uso nel motore

Nell'app, apri **Impostazioni → I miei provider** e incolla il link raw in **Lista automatica**. Lascia vuoto il campo **Token GitHub** se presente.

```text
https://raw.githubusercontent.com/antocorvo3000/recupero-provider-txt/main/provider.txt
```

Il motore desktop accetta lo stesso URL come feed oppure il TXT come file di input.

Il file \`provider-logos.json\` contiene le icone dichiarate dai profili e dai resolver delle fonti. L'app legge questo indice dalla stessa cartella del TXT.


Il file `provider-profiles.json` pubblica i profili dei domini, i parser candidati dichiarati dalle fonti, gli alias e i mirror pubblici dei server video supportati, e i relativi abbinamenti. L'app aggiorna le associazioni dalla stessa cartella del TXT. Le fonti forniscono metadati che il motore applica agli adattatori Rust disponibili. Le variazioni del codice degli adattatori richiedono una build.

Il file `provider-adapters.json` è una mappa host -> profilo per l'identificazione dinamica dei siti.

## Aggiornamento automatico delle regole

GitHub Actions ricontrolla ogni ora le fonti configurate in `fonti.json`. Il generatore salva l'ultima acquisizione valida per ciascuna fonte, con revisione, domini e profili, in `snapshot.json`. Una fonte che risponde con un errore conserva la sua acquisizione precedente. I file usati dall'app contengono le regole pubblicate e omettono le revisioni e i nomi dei repository sorgente.

Un repository GitHub già configurato può dichiarare correzioni dati in `provider-rules.json` alla radice della revisione scaricata. Lo schema versione 1 accetta le mappe opzionali `providers`, `candidates`, `video` e `video_mirrors`. I domini dei cataloghi devono provenire dalla stessa revisione già letta dal generatore. I nomi degli adattatori e dei resolver devono essere già riconosciuti per quella fonte. Il documento può ordinare i candidati, aggiungere alias video compatibili e dichiarare i relativi mirror. I consumer continuano a usare `provider.txt` e i file JSON affiancati.

Un documento sconosciuto o non valido non sostituisce le regole funzionanti. Il generatore legge Git come fonte di dati. Un nuovo comportamento eseguibile richiede verifica del codice Rust e una nuova build.
