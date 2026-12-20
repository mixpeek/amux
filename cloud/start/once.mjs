// Spend an id exactly once: the admin page's emailed sign-in links (admin.mjs). A Durable Object is
// the one strongly consistent store a Worker has, so two clicks racing at different edges cannot
// both win, which KV (eventually consistent) would allow. Spent ids are dropped after a day; a link
// lives 15 minutes.
const DAY = 86400e3;

export class Once {
  constructor(ctx) {
    this.sql = ctx.storage.sql;
    this.sql.exec(`CREATE TABLE IF NOT EXISTS spent (id TEXT PRIMARY KEY, ts INTEGER NOT NULL)`);
  }
  async fetch(req) {
    const { id } = await req.json().catch(() => ({}));
    if (typeof id !== 'string' || !id) return Response.json({ error: 'id required' }, { status: 400 });
    this.sql.exec(`DELETE FROM spent WHERE ts < ?`, Date.now() - DAY);
    if ([...this.sql.exec(`SELECT 1 FROM spent WHERE id=?`, id)].length) return Response.json({ used: true });
    this.sql.exec(`INSERT INTO spent(id,ts) VALUES(?,?)`, id, Date.now());
    return Response.json({ used: false });
  }
}

// true the first time `id` is seen under `scope`, false after that.
export async function spendOnce(env, scope, id) {
  const r = await env.ONCE.get(env.ONCE.idFromName(`${env.MODE}:${scope}`)).fetch('https://once/', { method: 'POST', body: JSON.stringify({ id }) });
  const d = await r.json();
  if (!r.ok) throw new Error(`once: ${d.error || r.status}`);
  return !d.used;
}
