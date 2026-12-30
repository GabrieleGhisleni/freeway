# Usare freeway

freeway è un endpoint OpenAI-compatibile (solo chat). Impostazioni per qualsiasi client:

| | |
|---|---|
| `base_url` | `https://freeway.gabrieleghisleni.dev/v1` (in locale: `http://127.0.0.1:4100/v1`) |
| `api_key` | uno dei `ROUTER_TOKENS` configurati sul Pi |
| `model` | `smart`, `balanced`, `fast` oppure un modello preciso (vedi sotto) |

Il token si chiede a chi gestisce il server e **non va mai scritto nel repo**: negli esempi è `$TOKEN`.
Se ne gestisci il Pi: `deploy/env.sh new-token` ne crea uno nuovo (vedi [deploy.md](deploy.md)).

Prova veloce, senza consumare quote dei provider (`fake` risponde con testo inventato in locale):

```bash
curl https://freeway.gabrieleghisleni.dev/v1/chat/completions -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"model":"fake","messages":[{"role":"user","content":"Ciao!"}]}'
```

## Come si chiama

È un normale endpoint OpenAI: `base_url = https://freeway.gabrieleghisleni.dev/v1`, `api_key = <uno dei ROUTER_TOKENS>`
(`Authorization: Bearer ...`, oppure l'header `x-api-key`).

```bash
curl https://freeway.gabrieleghisleni.dev/v1/chat/completions \
  -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"model":"smart","messages":[{"role":"user","content":"Ciao!"}]}'
```

```python
from openai import OpenAI

client = OpenAI(base_url="https://freeway.gabrieleghisleni.dev/v1", api_key="<uno dei ROUTER_TOKENS>")
r = client.chat.completions.create(model="smart", messages=[{"role": "user", "content": "Ciao!"}])
print(r.choices[0].message.content)
```

Funzionano streaming, tool calling e immagini, **se** il modello scelto li supporta (il router salta gli endpoint che dichiarano di no).
Esiste solo la chat: niente embeddings, niente formato Anthropic.

### Cosa mettere in `model`

| Valore | Cosa succede |
|---|---|
| `smart`, `balanced`, `fast` | **Tier**: prova i modelli migliori del tier, poi quelli dei tier di riserva |
| `gemini-3.8-flash` | **Sempre lo stesso modello**, su qualunque provider lo abbia. Non scala ad altri modelli |
| `openrouter/nvidia/nemotron-3.5-super-vl:free` | **Un solo endpoint** di un solo provider (`<provider>/<id del provider>`) |
| `fake` | Risposta **inventata in locale**, nessun provider contattato (vedi [README](../README.md#modello-fake)) |

I nomi validi si leggono con `GET /v1/models`.

### Header della richiesta (opzionali)

| Header | Valori | Effetto |
|---|---|---|
| `x-router-fallback` | `auto` (default) | i tier scalano ai tier di riserva; un modello per nome non cambia modello |
| | `none` | resta nel tier/modello richiesto; se non c'è niente risponde 503 |
| | `tier` | anche un modello per nome, se fallisce, scala ai modelli del suo tier |
| `x-router-session` | un id qualsiasi | tiene la conversazione sullo stesso modello finché risponde (120 min) |

### Header della risposta: chi ha risposto

`x-router-model`, `x-router-tier` (o `unrated`), `x-router-provider`, `x-router-upstream-model`, `x-router-attempts` (tentativi, compreso quello riuscito).
Guardali: un tier può **declassare** in silenzio (`smart` può rispondere con un modello `balanced`, o come ultima risorsa con uno `unrated`). Per non declassare usa `x-router-fallback: none`.

### Ragionamento (reasoning)

Il router **inoltra il body così com'è**, quindi il ragionamento si controlla con il parametro standard OpenAI `reasoning_effort`, in ogni richiesta:

```python
client.chat.completions.create(model="fast", reasoning_effort="none", messages=[...])
```

- `"none"` è l'unico valore **verificato**: spegne il ragionamento su OpenRouter e su Google (un modello `fast`: ~9 s e ~390 token con ragionamento, meno di 1 s senza; `gemini-3.5-flash`: 5,9 s contro 2,0 s). Su OpenCode non è stato possibile provarlo (429).
- `"minimal"`, `"low"`, `"medium"`, `"high"` non sono stati provati; su OpenRouter `low` riduce il ragionamento ma non lo toglie.
- Senza il parametro ogni modello fa come vuole: è la scelta per i tier alti, dove il ragionamento serve.
- Non usare l'oggetto `reasoning: {...}` di OpenRouter: Google lo rifiuta con 400. Un modello che rifiuta il valore risponde 400: il router non lo mette in pausa e prova l'endpoint dopo.
- Scorciatoie pronte: `smart-no-reason` e `balanced-no-reason` sono il tier `smart` / `balanced` con `reasoning_effort: "none"` già impostato dal router (sezione `variants` di `config.yaml`; sovrascrivono il valore del client).

### Errori

| Codice | Significato |
|---|---|
| 400 `context_length_exceeded` | la stima del testo più i token di output richiesti supera la finestra di contesto di tutti gli endpoint compatibili |
| 401 | token mancante o sbagliato |
| 404 | modello o tier sconosciuto (il messaggio elenca i tier) |
| 413 `request_too_large` | il body JSON supera 8 MiB, comprese le immagini codificate in base64, oppure il provider applica un limite più basso |
| 429 `rate_limit_exceeded` | il token ha raggiunto il limite di richieste. `Retry-After` indica quanti secondi aspettare |
| 503 `all_providers_failed` | tutti gli endpoint provati hanno fallito; il messaggio li riassume per tipo (es. `5 rate_limit, 2 server`), `error.tried` dice cosa è successo a ciascuno, `retry-after` indica quando uno si libera |
| 503 `all_providers_busy` | tutto è in pausa; header `retry-after` con i secondi |
| 503 `no_endpoint` | nessun provider caricato, tier vuoto con `fallback: none`, o nessun modello supporta tool/immagini |
| 503 `request_timeout` | è scaduto il tempo complessivo della richiesta |

Un errore del router è sempre un JSON con `error.type`. Non usa mai 502 né 504: Cloudflare, davanti al server, li sostituisce con una sua pagina HTML.

Chat e Decision API hanno un limite complessivo di 90 secondi (`total_request_timeout` in `config.yaml`). Tutti i tentativi condividono la stessa scadenza.
Se lo streaming è già iniziato, freeway invia l'errore `request_timeout` in un evento SSE, chiude il flusso e registra il consumo come incompleto.
Le stesse API condividono un limite di 30 richieste per token negli ultimi 60 secondi (`requests_per_minute_per_token` in `config.yaml`, disattivabile con `0`). Se l'autenticazione è disattivata, il limite è condiviso fra le richieste anonime.

Gli endpoint con una finestra di contesto nota e troppo piccola vengono saltati prima dei tentativi. I provider calcolano i token esatti, compresi quelli delle immagini.

### Altri endpoint

`GET /health` è pubblico. Gli altri endpoint richiedono il token.

| Endpoint | Cosa fa |
|---|---|
| `GET /v1/models` | tier e modelli con tier, punteggio e provider |
| `GET /v1/models/{id}` | un solo tier o modello (anche `<provider>/<id>`); 404 `model_not_found`. |
| `GET /admin/status` (*) | provider attivi/saltati, punteggi, modelli per tier con pause ed errori, elenco `unrated` |
| `GET /admin/info` (*) | pause attive, riuscite e fallimenti nelle ultime 24 ore per modello e provider (`window_seconds: 86400`), errori per tipo e categoria dell'ultimo fallimento (`last_failure_kind`). |
| `GET /admin/usage` (*) | consumi persistenti per token, provider e modello; dettagli in [README](../README.md#token-con-nome-e-consumi) |
| `POST /admin/refresh` (*) | rilegge subito gli elenchi dei provider |
| `GET /health` | 200 con `{"status":"ok","models":N}` quando il servizio è pronto. 503 con `status: "starting"` durante il primo caricamento o `status: "unavailable"` se nessun provider attivo ha modelli. `models` conta i modelli caricati dai provider. |
| `POST /v1/systemone` | Decision API (vedi [README](../README.md#decision-api)) |

(*) Da internet rispondono 404: il tunnel li blocca. Si usano dal Pi: `ssh rpi 'curl -H "Authorization: Bearer $TOKEN" http://127.0.0.1:4100/admin/status'`.

Con i provider disattivati o privi di chiavi, il servizio risponde 200 con `models: 0` dopo l'inizializzazione ed è possibile usare `fake`.

Le pause e i contatori delle ultime 24 ore, aggregati al minuto, sono salvati in `data/health.json` (`health_file` in `config.yaml`, `null` = solo memoria). Al primo avvio con un file precedente vengono mantenute le pause ancora attive e la finestra dei nuovi contatori parte da zero.
Il salvataggio avviene in background con sostituzione atomica del file e viene completato allo spegnimento regolare.

## Preferire un provider

In chat e nella Decision API puoi aggiungere `"preferred_provider": "openrouter"` al JSON. Con un tier o una variante, Freeway prova prima gli endpoint di quel provider nel tier corrente, in ordine di punteggio. Poi prova gli altri provider dello stesso tier prima di scendere al successivo. Il modello della sessione mantiene la precedenza. Le richieste per modello o endpoint preciso restano invariate.

Puoi impostare `preferred_provider: openrouter` in config.yaml come valore predefinito. Il campo nella richiesta prevale. Se il provider è sconosciuto o indisponibile, resta l'ordine normale. Il campo deve essere una stringa non vuota.

## Usare un solo provider

In chat e nella Decision API aggiungi `"fixed_provider": "openrouter"` al JSON. Freeway può cambiare modello o tier secondo le regole di fallback, ma usa solo quel provider, anche con una sessione attiva. Il vincolo vale anche per modelli ed endpoint indicati per nome. Se nessun endpoint corrisponde, ricevi 503.

Puoi impostare `fixed_provider: openrouter` in `config.yaml`. Il valore nella richiesta sostituisce quello configurato e ha precedenza su `preferred_provider`. Usa il nome esatto del provider. Una stringa vuota o un valore di altro tipo nella richiesta produce 400.
