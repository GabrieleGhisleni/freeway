# Deploy su Raspberry Pi con Cloudflare Tunnel

Il binario Rust si compila **sul PC** (Docker) e si carica sul Pi: sul Pi non serve Rust né Docker.
Il server ascolta solo su `127.0.0.1`; a esporlo su internet ci pensa un Cloudflare Tunnel, cioè una connessione **in uscita** dal Pi (nessuna porta da aprire sul router).
Il deploy si può fare a mano dal PC (`deploy/deploy.sh`) oppure in automatico: GitHub Actions compila e pubblica una release, il Pi la scarica da solo (vedi *Aggiornamento automatico*).

```
client ──HTTPS──> Cloudflare ──tunnel──> cloudflared (Pi) ──> freeway 127.0.0.1:4100
```

Servono: un Pi con Linux a 64 bit (`uname -m` → `aarch64`) raggiungibile via SSH (qui l'host `rpi` in `~/.ssh/config`, utente con `sudo` senza password), un dominio su Cloudflare, Docker sul PC.

## Secrets

Le chiavi dei provider e `ROUTER_TOKENS` stanno **solo** nel `~/freeway/.env` del Pi (permessi 600). Non passano da git né da GitHub, e `deploy.sh` non le tocca.

```bash
deploy/env.sh keys         # nomi delle variabili sul Pi, valori nascosti
deploy/env.sh set GEMINI_API_KEY   # chiede il valore senza mostrarlo, aggiorna e riavvia
deploy/env.sh new-token    # aggiunge un token casuale a ROUTER_TOKENS, lo stampa una volta, riavvia
deploy/env.sh edit         # apre il .env remoto nell'editor
```

Un token per app: per togliere l'accesso a un'app lo cancelli con `edit` e il servizio si riavvia.
Se `.env` o `ROUTER_NAMED_TOKENS` non sono validi, freeway termina con codice 78 e systemd attende la correzione della configurazione. `env.sh` interroga `/health` dopo il riavvio e segnala se il servizio non torna pronto.

## Prima installazione

**1. Sul Pi: cartella, `.env`, servizio.**

```bash
mkdir -p ~/freeway/data
nano ~/freeway/.env        # modello: .env.example (chiavi dei provider e ROUTER_TOKENS)
chmod 600 ~/freeway/.env
```

Poi copia [deploy/freeway-rust.service](../deploy/freeway-rust.service) in `/etc/systemd/system/freeway.service` e abilitalo. L'unità usa `ggabry` e `/home/ggabry/freeway`, come il Pi di produzione. Adatta l'utente e i percorsi se installi il servizio altrove.

```bash
sudo systemctl daemon-reload && sudo systemctl enable freeway
```

**2. Dal PC: primo deploy.**

```bash
deploy/deploy.sh
```

Compila, carica binario e `config.yaml` e avvia il servizio. Prova in locale sul Pi:

```bash
curl -i http://127.0.0.1:4100/health
```

**3. Sul Pi: Cloudflare Tunnel.**
Installa `cloudflared` (pacchetto `linux-arm64` da github.com/cloudflare/cloudflared/releases), poi:

```bash
cloudflared tunnel login          # apri il link nel browser, scegli il dominio e autorizza
cloudflared tunnel create freeway
cloudflared tunnel route dns freeway freeway.tuodominio.com
```

Crea `/etc/cloudflared/config.yml` e copia lì il file di credenziali del tunnel (`~/.cloudflared/<ID>.json`, `chmod 600`):

```yaml
tunnel: <ID del tunnel>
credentials-file: /etc/cloudflared/<ID del tunnel>.json
ingress:
  - hostname: freeway.tuodominio.com
    path: ^/admin
    service: http_status:404          # /admin/* resta raggiungibile solo dal Pi
  - hostname: freeway.tuodominio.com
    service: http://127.0.0.1:4100
  - service: http_status:404
```

```bash
sudo cloudflared service install
```

**4. Prova da fuori.**

```bash
curl -i https://freeway.tuodominio.com/health
```

Il server inizia ad ascoltare mentre carica il catalogo. `/health` risponde 503 con `status: "starting"` durante l'inizializzazione e 200 con `status: "ok"` appena è disponibile almeno un modello. La risposta indica il numero di modelli caricati. Le sonde NVIDIA continuano in background.

Il dominio in uso è `freeway.gabrieleghisleni.dev` e il tunnel si chiama `freeway`. Come chiamare il servizio: [uso.md](uso.md).

## Aggiornamento automatico (release + timer sul Pi)

A ogni push su `main` che tocca `rust/`, `config.yaml` o la build, [release.yml](../.github/workflows/release.yml) controlla la formattazione, esegue Clippy e i test, compila per aarch64 e pubblica una release GitHub (`freeway-aarch64.tar.gz` + `.sha256`, si tengono le ultime 5). Non servono segreti né accessi al Pi.
Sul Pi, `freeway-update.timer` lancia ogni 10 minuti [pi-update.sh](../deploy/pi-update.sh). Lo script invia una richiesta HEAD a github.com per sapere l'ultima release. Se è nuova la scarica in una cartella temporanea, controlla lo sha256, sostituisce `freeway` e `config.yaml`, riavvia e prova `/health`. Se il servizio non è pronto entro 120 s rimette i file precedenti e non riprova quella release (`~/freeway/RELEASE_FAILED`). Un solo aggiornamento alla volta (`flock`), priorità bassa, nessun riavvio se la versione non cambia. `.env` e `data/` non si toccano.

Installazione, una volta sola (dal PC):

```bash
scp deploy/pi-update.sh rpi:freeway/update.sh
scp deploy/freeway-update.service deploy/freeway-update.timer rpi:/tmp/
ssh rpi 'chmod 755 ~/freeway/update.sh && sudo cp /tmp/freeway-update.* /etc/systemd/system/ && sudo systemctl daemon-reload && sudo systemctl enable --now freeway-update.timer'
```

Controllo: `ssh rpi 'cat freeway/RELEASE; journalctl -u freeway-update -n 20'`. Per fermare gli aggiornamenti: `sudo systemctl disable --now freeway-update.timer`. `deploy.sh` resta valido per un deploy immediato (poi `RELEASE` e `VERSION` possono differire: il timer reinstalla l'ultima release solo se cambia).

## Aggiornare a mano

```bash
deploy/deploy.sh
```

Esegue `cargo test`, compila per aarch64, carica binario e `config.yaml`, riavvia e controlla che risponda. Prima di partire rifiuta se non sei su `main` o se ci sono modifiche non committate, così sul Pi finisce solo codice che è nel repo.

Il watchdog considera i 503 JSON di `/health` un segnale che il processo risponde. Aggiorna la copia installata di [freeway-watchdog.sh](../deploy/freeway-watchdog.sh) sul Pi prima di installare una release con questo endpoint.

| Opzione | Effetto |
|---|---|
| `--no-build` | riusa l'ultima build |
| `--skip-tests` | salta `cargo test` |
| `--force` | permette un altro branch o modifiche non committate |

Variabili: `DEPLOY_HOST` (default `rpi`), `DEPLOY_DIR` (default `freeway`, relativa alla home del Pi).
Sul Pi, `~/freeway/VERSION` dice quale commit è in esecuzione.

`config.yaml` viene **sovrascritto** a ogni deploy con quello del repo: le modifiche alla configurazione si fanno nel repo, non sul Pi.
Un deploy conserva le pause e i contatori in `data/health.json` e i consumi e la cache punteggi in `data/freeway.sqlite3`. Lo spegnimento regolare salva la salute e scarica la coda dei consumi prima di terminare (vedi il [README](../README.md#token-con-nome-e-consumi)).

## Operazioni

```bash
ssh rpi 'journalctl -u freeway -f'                 # log del router
ssh rpi 'journalctl -u cloudflared -f'             # log del tunnel
ssh rpi 'cat freeway/VERSION; systemctl is-active freeway cloudflared'
ssh rpi 'curl -s -H "Authorization: Bearer $(grep ^ROUTER_TOKENS freeway/.env | cut -d= -f2 | cut -d, -f1)" http://127.0.0.1:4100/admin/status'
```

**Log.** `freeway` e `cloudflared` scrivono su stdout e li raccoglie il journal di systemd. Raspberry Pi OS lo tiene in RAM (`Storage=volatile`): si perde a ogni riavvio. Per tenerlo su disco, con limiti, sul Pi:

```bash
sudo mkdir -p /etc/systemd/journald.conf.d
sudo tee /etc/systemd/journald.conf.d/90-freeway.conf <<'EOF'
[Journal]
Storage=persistent
SystemMaxUse=200M
SystemKeepFree=2G
MaxRetentionSec=1month
EOF
sudo systemctl restart systemd-journald && sudo journalctl --flush
```

Il file non supera i 200 MB, lascia sempre 2 GB liberi e butta le righe più vecchie di un mese. Per vedere quali modelli falliscono: `ssh rpi "journalctl -u freeway --since '-1d' | grep ' failed:'"` (ogni riga dice modello, errore, stato HTTP e pausa); le richieste riuscite hanno `ok in ... after N failed attempt(s)`.

**Sicurezza.** Il token è l'unica difesa: chi lo ha consuma le quote gratuite dei provider. Usa token lunghi e casuali (uno per app) e, se uno trapela, toglilo con `deploy/env.sh edit`. Su internet i prompt passano da Cloudflare e, con i modelli gratuiti, dal provider che li serve: niente dati sensibili.

**Annullare tutto.** `sudo systemctl disable --now cloudflared` chiude subito l'accesso da internet; per cancellare il tunnel: `cloudflared tunnel delete freeway` e il record DNS dalla dashboard Cloudflare.
