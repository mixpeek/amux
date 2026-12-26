// Which interactive figure each amux.io page carries.
//
// The owner, 2026-12-26: every figure on the site is an animated vector a visitor can play with, on every page.
// scripts/site-header.mjs --fix places one on any content page that has none, and the site-header test fails a
// page without one. A page can place its own <figure class="vx" data-scene="..."> by hand; it is then left alone.
// The scenes are drawn in VectorCraft (assets/scenes/draw.mjs) and played by site/ix/scenes.js.

export const SCENE_V = '20261226';

// What a visitor can do (the caption), and the still picture in words (for screen readers and search).
export const SCENES = {
  night: ['Drag the sun from 9 pm to 7 am. Tap the orange bar when it asks.', 'A night of work on amux. Five workers fill their lanes with jobs from 9 pm to 7 am as the sun crosses the sky, and one job waits for a person to decide.'],
  relay: ['Drag a job onto a worker, or tap it.', 'Jobs go from a list to four workers. Each job runs along a lane, is checked, and lands in Done.'],
  phone: ['Swipe the card right to approve, left for later.', 'Three workers run while one waits. Its question shows as a card on a phone, and the answer sets the worker going again.'],
  limit: ['Turn the dial past the usage limit.', 'A dial of the night. Work stops at a usage limit at 12:55, waits, and resumes by itself when the limit resets at 3:10.'],
  branches: ['Start an agent. When its tests pass, tap its branch to merge.', 'Four agents, each on its own git worktree, branch off main, pass their tests and merge back.'],
  sorter: ['Watch the usual ones file themselves. Decide the odd one.', 'Papers ride a belt through amux. The usual ones are filed, and the odd one goes to a desk with a question for a person.'],
  versus: ['Slide from one worker to six.', 'One agent doing one job at a time, above a team of up to six workers doing jobs side by side in the same night.'],
  lid: ['Tap the laptop or the phone. The server keeps working.', 'An amux server running four workers, with a laptop and a phone connected. The laptop closes and the workers keep going.'],
  box: ['Start a box and watch one goal get done.', 'A cloud machine opens, works through one goal, and deletes itself when the goal is met.'],
};

// Pages with no figure, and why.
const NONE = [
  [/^start\//, 'checkout: nothing sits between a buyer and the form'],
  [/^(privacy|terms)\//, 'legal text'],
  [/^(changelog|release-notes)\//, 'a dated log'],
  [/^tools\//, 'the tool itself is the interactive part'],
];
export const noScene = rel => (NONE.find(([re]) => re.test(rel)) || [])[1] || '';

// First match wins. The slug says what the page is about, so the figure shows that.
const RULES = [
  ['box', /\bboxes\b/],
  ['phone', /mobile|phone|iphone|pwa|telegram|remote-control|owner-alerts|read-aloud|voice|dictation|companion|simple-view|standing-approvals|offline|happy|happier|hapi|omnara|cc-pocket|notification|recorder|converse|messages|bluetooth|share-to/],
  ['limit', /limit|rotation|cost|pricing|billing|plan-monitoring|max-plan|token|finops|overnight|while-you-sleep|24-7|unattended|roi$|watchdog|self-healing|self-restarting|restart|crash|crashes|compaction|resume|cron|schedul|routines|context-window|metrics/],
  ['branches', /worktree|isolat|parallel-(?!security)|git-conflict|refactor|migration|monorepo|fork|feature-development|review|cloning|debt|commits|spec-driven|legacy|moderniz|code-gen|test-gen|endpoint/],
  ['lid', /sandbox|self-hosted|server|remote|tailscale|localhost|tunnel|ngrok|secret|security|session-pers|tmux|headless|single-file|sqlite|ollama|database|multiplexer|terminal|own-your-data|^cloud|agentapi|detached|disk|session-managers/],
  ['sorter', /business|email|connector|automation|calendar|crm|outbound|third-party|n8n|intent|sequences|bug-triage|documentation|problems|by-team/],
  ['relay', /orchestrat|agent-to-agent|coordination|kanban|board|team|protocol|splitting|graph|control-plane|swarm|fleet|groups|multi-agent|crewai|langch|langgr|autogen|sdk|task|squad|worker|sidecar/],
];
// Comparison pages leave out `versus`: beside another product's name it would read as a claim about that product.
const REST = { compare: ['relay', 'branches', 'lid', 'phone', 'night'], other: ['night', 'relay', 'versus', 'branches'] };
const TOPICS = [
  ['security', /security|secret|hardening|safety/], ['ops', /devops|ci-cd|infra|webhook|deploy|server|disk|logs|backend|rust|go-dev/], ['data', /\bml\b|ml-|data|research|eval|ai-engineers|metrics/],
  ['business', /business|email|crm|calls|outbound|calendar|^concierge|sequences|problems|by-team|intent/], ['review', /review|test|quality|debug|qa-|bug/], ['freelance', /agencies|freelanc|indie|solopreneur|solo-/],
];
const hash = s => [...s].reduce((h, c) => (h * 33 + c.charCodeAt(0)) >>> 0, 11);

export function sceneFor(rel) {
  if (rel === 'index.html') return { scene: 'night', topic: 'default' };
  const [section, slug] = rel.split('/'), key = slug === 'index.html' ? section : slug.replace(/^amux-vs-/, '').replace(/^ai-coding-while/, 'while');
  const rest = REST[section] || REST.other;
  const scene = (RULES.find(([, re]) => re.test(key)) || [rest[hash(key) % rest.length]])[0];
  return { scene, topic: (TOPICS.find(([, re]) => re.test(key)) || ['default'])[0] };
}

/** The markup of a figure. The <img> is a real picture until the script swaps in the live one. */
export function figure(scene, topic, cls = '', extra = '') {
  const [cap, alt] = SCENES[scene];
  return `<figure class="vx${cls ? ' ' + cls : ''}" data-scene="${scene}" data-topic="${topic}" data-label="${cap}"${extra}><div class="vx-stage"><picture><source media="(max-width: 640px)" srcset="/ix/art/${scene}-tall.svg?v=${SCENE_V}"><img src="/ix/art/${scene}-wide.svg?v=${SCENE_V}" width="1000" height="560" loading="lazy" decoding="async" alt="${alt}"></picture></div><figcaption>${cap}</figcaption></figure>`;
}

const AUTO_RE = /[ \t]*<figure class="vx" [^>]*data-auto>[\s\S]*?<\/figure>\n?/g;
const HEAD_RE = /[ \t]*(?:<link rel="stylesheet" href="\/ix\/scenes\.css[^>]*>|<script src="\/ix\/(?:topics|scenes)\.js[^>]*><\/script>)\n?/g;
export const HEAD = `  <link rel="stylesheet" href="/ix/scenes.css?v=${SCENE_V}">\n  <script src="/ix/topics.js?v=${SCENE_V}" defer></script>\n  <script src="/ix/scenes.js?v=${SCENE_V}" defer></script>`;
const handPlaced = html => /<figure class="vx/.test(html.replace(AUTO_RE, ''));

/** What is wrong with a page's figure, or ''. */
export function sceneProblem(rel, html) {
  const has = /<figure class="vx/.test(html);
  if (noScene(rel)) return '';
  if (!has) return 'no interactive figure (scripts/site-scenes.mjs)';
  if (handPlaced(html) && html.match(AUTO_RE)) return 'a placed figure and an automatic one';
  if (!handPlaced(html)) { const { scene, topic } = sceneFor(rel); if (!html.includes(figure(scene, topic, '', ' data-auto'))) return 'interactive figure differs from scripts/site-scenes.mjs'; }
  for (const m of html.matchAll(/<figure class="vx[^>]*data-scene="([^"]*)"/g)) if (!SCENES[m[1]]) return `unknown scene "${m[1]}"`;
  if (!html.split('</head>')[0].includes(HEAD)) return `scene files not at ?v=${SCENE_V} in <head>`;
  return '';
}

/** Put the figure where the page's opening answer ends: before its first section, or as an index page's banner. */
export function placeScene(rel, html) {
  if (noScene(rel) || handPlaced(html)) html = html.replace(AUTO_RE, '');
  if (!noScene(rel) && !handPlaced(html)) {
    html = html.replace(AUTO_RE, '');
    const { scene, topic } = sceneFor(rel), fig = `    ${figure(scene, topic, '', ' data-auto')}\n`;
    const h1 = html.search(/<h1[\s>]/), end = html.search(/<\/main>|<footer[\s>]/);
    let at;
    if (/<main class="idx">/.test(html)) { at = html.indexOf('</p>', html.indexOf('<p', h1)) + '</p>'.length; if (html[at] !== '\n') html = html.slice(0, at) + '\n' + html.slice(at); at++; }
    else {
      const rest = html.slice(h1).search(/<h2[\s>]|<div class="(?:related|cta)"/);
      at = rest < 0 || h1 + rest > end ? end : h1 + rest;
      // a heading inside a section or a card: go before the outermost box opened since the h1
      const open = [];
      for (const m of html.slice(h1, at).matchAll(/<(\/?)(section|div|article|aside|header|ul|ol)\b/g)) { if (m[1]) open.pop(); else open.push(h1 + m.index); }
      if (open.length) at = open[0];
      const line = html.lastIndexOf('\n', at) + 1; if (line > h1 && !html.slice(line, at).trim()) at = line;
    }
    html = html.slice(0, at) + fig + html.slice(at);
  }
  html = html.replace(HEAD_RE, '');
  return /<figure class="vx/.test(html) ? html.replace(/(\n)([ \t]*<link rel="stylesheet" href="\/stage\.css|<\/head>)/, `$1${HEAD}\n$2`) : html;
}
