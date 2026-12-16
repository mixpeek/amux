// On-device model runner for the Models tab (app.js _mdl*). Runs in a Web
// Worker so a model never blocks the page, and so the model library (loaded
// from a pinned CDN URL) runs without access to the page's owner token or
// DOM: it only sees the text it is asked to run on.
//
// Messages in:  {id, op: 'run', task, model, input, labels}
//               {id, op: 'load', task, model}
// Messages out: {id, ok, output?, error?, model, run_ms, load_ms?}
//   output is {text} (generate), {label, scores} (classify) or
//   {embedding, dims} (embed): the shape the server's normalizer expects.
//               {type: 'progress', model, file, progress}
const TRANSFORMERS = 'https://cdn.jsdelivr.net/npm/@huggingface/transformers@4.3.2';
let lib = null;
const pipes = new Map();

async function getLib() {
  if (!lib) {
    lib = await import(TRANSFORMERS);
    // Models come from the Hugging Face hub and are cached by the browser.
    lib.env.allowLocalModels = false;
  }
  return lib;
}

// zero-shot-classification takes any labels; text-classification returns the
// labels the model was trained on (e.g. POSITIVE/NEGATIVE).
function pipelineTask(task, model) {
  if (task === 'generate') return 'text-generation';
  if (task === 'embed') return 'feature-extraction';
  return /mnli|nli|zero-shot/i.test(model) ? 'zero-shot-classification' : 'text-classification';
}

async function getPipe(task, model) {
  const key = task + '|' + model;
  if (pipes.has(key)) return { pipe: await pipes.get(key), load_ms: 0 };
  const t0 = performance.now();
  const p = (async () => {
    const { pipeline } = await getLib();
    return pipeline(pipelineTask(task, model), model, {
      dtype: 'q8',
      progress_callback: (e) => {
        if (e && e.status === 'progress') self.postMessage({ type: 'progress', model, file: e.file, progress: Math.round(e.progress || 0) });
      },
    });
  })();
  pipes.set(key, p);
  try {
    const pipe = await p;
    return { pipe, load_ms: Math.round(performance.now() - t0) };
  } catch (e) {
    pipes.delete(key);
    throw e;
  }
}

self.onmessage = async (ev) => {
  const m = ev.data || {};
  const reply = (o) => self.postMessage(Object.assign({ id: m.id, model: m.model }, o));
  try {
    const { pipe, load_ms } = await getPipe(m.task, m.model);
    if (m.op === 'load') return reply({ ok: true, load_ms });
    const t0 = performance.now();
    let output;
    if (m.task === 'generate') {
      const r = await pipe(m.input, { max_new_tokens: 128 });
      const g = r[0] && r[0].generated_text;
      // A chat model answers with the whole conversation; the reply is last.
      output = { text: Array.isArray(g) ? String((g[g.length - 1] || {}).content || '') : String(g || '') };
    } else if (m.task === 'embed') {
      const t = await pipe(m.input, { pooling: 'mean', normalize: true });
      const embedding = Array.from(t.data, x => Math.round(x * 1e5) / 1e5);
      output = { embedding, dims: embedding.length };
    } else if (pipelineTask(m.task, m.model) === 'zero-shot-classification') {
      const r = await pipe(m.input, m.labels || []);
      output = { label: r.labels[0], scores: Object.fromEntries(r.labels.map((l, i) => [l, Math.round(r.scores[i] * 1000) / 1000])) };
    } else {
      const r = await pipe(m.input, { top_k: null });
      const list = Array.isArray(r) ? r : [r];
      output = { label: list[0].label, scores: Object.fromEntries(list.map(x => [x.label, Math.round(x.score * 1000) / 1000])) };
    }
    reply({ ok: true, output, run_ms: Math.round(performance.now() - t0), load_ms });
  } catch (e) {
    reply({ ok: false, error: String((e && e.message) || e) });
  }
};
