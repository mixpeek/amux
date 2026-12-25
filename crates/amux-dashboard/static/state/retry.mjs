// The page's automatic retries for requests the outbox does not hold.
//
// Reads: one a person pressed for is tried again on a dropped connection or a
// 502/503/504. A poll is not: its next tick is the retry.
//
// Writes the outbox may not queue (an answer needed now): sent again only when
// the server says it never got the first one. The server records every write's
// interaction id before running it, so "404, no such interaction" is proof, and
// any other answer means the first one arrived and must not run twice.
export const RETRY_READ_MS = Object.freeze([400, 1500]);
const PASSING = new Set([502, 503, 504]);
const pause = ms => new Promise(done => setTimeout(done, ms));

export function createRetry({fetch, status, online = () => true, sleep = pause, random = Math.random, now = Date.now,
  diagnostic = () => {}, budget = 10, windowMs = 60000}) {
  // A server in trouble must not get three times the load from every page.
  let spent = [];
  function allowed() {
    spent = spent.filter(t => now() - t < windowMs);
    if (!online() || spent.length >= budget) return false;
    spent.push(now());
    return true;
  }
  const path = input => String(input).split('?')[0];
  async function read(input, init) {
    for (let n = 0; ; n++) {
      let response, error;
      try { response = await fetch(input, init); } catch (e) { error = e; }
      const passing = error ? !init?.signal?.aborted && error.name !== 'AbortError' : PASSING.has(response.status);
      if (!passing || n >= RETRY_READ_MS.length || !allowed()) {
        if (n) diagnostic({verdict:passing ? 'read_retry_gave_up' : 'read_retry_recovered', path:path(input), attempts:n + 1, measured:true, n_considered:1});
        if (error) throw error;
        return response;
      }
      const asked = Number(response?.headers.get('Retry-After')) * 1000 || 0;
      await sleep(Math.min(5000, Math.max(asked, RETRY_READ_MS[n] * (0.75 + random() / 2))));
    }
  }
  async function write(id, input, init) {
    try { return await fetch(input, init); }
    catch (error) {
      if (init?.signal?.aborted || error.name === 'AbortError' || !allowed()) throw error;
      await sleep(RETRY_READ_MS[0]);
      let seen;
      try { seen = await status(id); } catch (_) { throw error; }
      if (seen !== 404) throw error;
      diagnostic({verdict:'write_resent_unreached', interaction_id:id, path:path(input), measured:true, n_considered:1});
      return fetch(input, init);
    }
  }
  return {read, write};
}
