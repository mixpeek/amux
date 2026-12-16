# Models

The Models tab and `/api/inference` (`crates/amux-server/src/api/models.rs`) let you add a
model, say where it may run, and run it from the dashboard, a worker or an app with one call.

## Two nouns

A **model** is an entry in the registry:

| Field | Meaning |
|---|---|
| `id` | Stable id, made from the name (`mobilebert-zero-shot`). |
| `name` | What you call it. |
| `source` | `ollama` (an Ollama tag), `hf` (a Hugging Face id that transformers.js loads) or `openai` (a model name at an OpenAI-compatible endpoint). |
| `ref` | The tag, Hugging Face id or endpoint model name. |
| `tasks` | `generate`, `classify`, `embed`. The first is the default. |
| `runs_on` | Where it may run: `server`, `endpoint`, `device`, `browser`, `ios`, `mac` or a runner id. Empty means anywhere that can run its source. |
| `url`, `api_key_env` | For `openai` only: the base URL (`http://127.0.0.1:8080/v1`) and the NAME of a `server.env` variable holding its key. The key itself is never stored. |

The registry is kept in the `prefs` table under `models_registry`. Until someone changes it, amux
lists four seeded defaults (SmolLM2 135M on Ollama, MobileBERT zero-shot, DistilBERT sentiment and
MiniLM embeddings on devices). Each can be removed; removing all leaves an empty registry.

A **runtime** is where a model runs:

| Runtime | Runs | Install |
|---|---|---|
| `server` | `ollama` models, through Ollama on the amux server's machine (`AMUX_OLLAMA_URL`). | An Ollama pull. |
| `endpoint` | `openai` models: the server calls the model's `url`. | Nothing: the endpoint serves it. |
| a device runner | `hf` models, with transformers.js in WebAssembly, in an open amux window (Chrome, the iPhone app, the Mac app) that has **Run models on this device** on. | The runner downloads it into its cache (also on first run). |

## API

Listing and running are open to workers. Adding, changing, removing and installing are the
owner's (an agent's request is refused with `owner_only`).

```bash
curl -sk "$AMUX_URL/api/inference/models"     # every model, the runtimes it may use, and whether it is installed there
curl -sk "$AMUX_URL/api/inference/runtimes"   # every runtime: status, tasks, what it holds (alias /targets)

curl -sk -X POST -H 'Content-Type: application/json' "$AMUX_URL/api/inference/run" \
  -d '{"model": "mobilebert-zero-shot", "input": "the heater died", "labels": ["positive", "negative"]}'
```

`POST /api/inference/run {model?, target?, task?, input, labels?}`:

- `model` is a registry id, name or ref. A name not in the registry runs only when `target` points
  at a runtime that already holds it (an Ollama tag pulled on the server, a model in a runner's
  cache); otherwise the answer is 404 `unknown_model` with the registered ids.
- `target` is optional. Omitted, the first live runtime the model may use runs it, preferring one
  that already holds it. A kind (`browser`, `ios`, `mac`) means the newest live runner of that
  kind; `device` means any runner. One window per device serves. It confirms each job within 10 s;
  one that does not is listed as not answering, and unless you named that runner the job moves to
  the next that fits.
- `task` defaults to the model's first task. `classify` needs two or more `labels`, except a model
  that has its own (a sentiment model).
- The older shape with no model (`{target, task, input, labels}`) runs the target's default.

Every success has one shape: `{ok, target, kind, model, model_id, model_name, task, latency_ms,
output}`, where `output` is `{text}`, `{label, scores}` or `{embedding, dims}`. Every refusal has
`{ok: false, code, error}`:

| Code | Means |
|---|---|
| `unknown_model` | Not registered and not held by the target. |
| `wrong_runtime` | The source cannot run there (an `hf` model on `server`). |
| `not_allowed_here` | `runs_on` does not include that runtime. A model is never moved elsewhere. |
| `runtime_offline` | Nowhere it may run is live now. |
| `task_not_supported` | The model does not do that task. |
| `run_failed` | The runtime failed, or answered without a usable result. |

Registry changes (owner): `POST /api/inference/models {name, source, ref, tasks, runs_on?, url?,
api_key_env?}`, `PATCH /api/inference/models/{id}` (name, tasks, runs_on, url; source and ref stay),
`DELETE /api/inference/models/{id}`, `POST /api/inference/models/{id}/install {target?}`,
`POST /api/inference/ollama/pull {model}`.

## Logs

`target: amux::models` in `~/.amux/logs/server-rs.log`:

- `verdict=model_infer` for every run, with target, model, task, latency and outcome.
- `verdict=model_output_unusable` when a runtime said ok with nothing usable for the task. The
  caller gets `run_failed`, never an empty success.
- `verdict=model_run_refused`, `model_registry_changed`, `model_registry_unreadable`,
  `model_install`, `ollama_pull`, `model_runner_connected` / `_disconnected`,
  `model_runner_not_answering`, `model_run_moved`, `model_job_rehomed`, `model_runner_reconnect_storm`.
- The dashboard beacons `model_result_unusable` to `/api/client-debug` if a result it is asked to
  show has nothing to show.

## The "undefined" results (2026-12-16)

The tab showed "Done." over results reading `undefined`. `/api/inference/run` went through the
dashboard's offline outbox, which bounds a write at 15 s. A first run on a device downloads the
model and takes longer, so the page aborted the request, queued it, and answered with its own
placeholder `{ok: true, queued: true}`, which has no output. `/api/inference/` is now in
`_OUTBOX_SKIP` (and `_OUTBOX_ANSWER_NOW`, which drops any already queued), and the renderer
treats an answer with nothing to show as a failure. Regression test:
`e2e/models-result-view.test.mjs`.
