// Each target's server starts workers in its own tmux server, which outlives the
// server Playwright stops. Close it with the run (see closeTmux). A run that is
// killed skips this; the next run's reapStaleTmp closes what it left.
import { closeTmux } from './tmp-reap';

export default function globalTeardown() {
  const homes = Object.values(JSON.parse(process.env.AMUX_E2E_HOMES || '{}') as Record<string, string>);
  const closed = homes.reduce((n, h) => n + closeTmux(h), 0);
  console.log(`[e2e] closed ${closed} private tmux server(s) of ${homes.length} (verdict=e2e_tmux_closed)`);
}
