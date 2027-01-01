'use strict';
// Everything shown comes in as text, never as HTML: names are made up by whoever has a key.

const EVERY = 2000;
const ROWS = 50;
const $ = (id) => document.getElementById(id);

let key = sessionStorage.getItem('key');
let started = null;     // tells one run of the server from the next
let models = [];        // in the config's order
let coloured = [];      // the first three that spoke; more colours can't all be told apart
let done = [];          // finished requests, oldest first
let now = Date.now();   // the server's clock
let rows = ROWS;
let timer = null;
let asking = false;
let heard = null;
let drawn = null;       // what the charts were last drawn for
let plotted = null;
let admin = false;
let latest = null;      // the last answer
let chosen = null;      // the request in the address
let shown = null;       // the one on the page
let part = 'read';
let logged = [];
let reading = false;
let restarting = false; // asked for on this page
let outcome = false;    // it's back, and this page has yet to say how it went
let checker = null;
let checks = 0;
const samples = new Map(); // of the hardware, since the page was opened
const sent = new Map();    // the texts an admin looked at
const known = new Map(); // what the page has for each model, kept so that a button stays put while it's pressed

function make(tag, props = {}, ...inside) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith('data-') || k.startsWith('aria-') || k === 'role') e.setAttribute(k, v);
    else e[k] = v;
  }
  e.append(...inside.filter((i) => i !== null && i !== undefined));
  return e;
}

function draw(tag, props = {}, ...inside) {
  const e = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(props)) e.setAttribute(k, v);
  e.append(...inside);
  return e;
}

// ---------------------------------------------------------------- how things are written

const none = '–';
const plural = (n, one) => `${n.toLocaleString()} ${one}${n === 1 ? '' : 's'}`;
const MIB = 2 ** 20;
const size = (bytes) => bytes === null || bytes === undefined ? none
  : bytes < 100 * MIB ? `${(bytes / MIB).toFixed(0)} MiB` : `${(bytes / (1024 * MIB)).toFixed(1)} GiB`;
const seconds = (ms) => ms === null || ms === undefined ? none : ms < 100 ? `${Math.round(ms)} ms`
  : ms < 9950 ? `${(ms / 1000).toFixed(2)} s` : `${(ms / 1000).toFixed(1)} s`;
const times = (x) => x === null ? none : `${x.toFixed(2)}×`;

function span(s) {
  if (s < 60) return `${s.toFixed(s < 10 ? 1 : 0)} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor(s % 3600 / 60)} min`;
  return `${Math.floor(s / 86400)} d ${Math.floor(s % 86400 / 3600)} h`;
}

function clock(t, long) {
  const d = new Date(t);
  const time = d.toLocaleTimeString([], long ? {} : { hour: '2-digit', minute: '2-digit' });
  const today = d.toDateString() === new Date(now).toDateString();
  return today ? time : `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })}, ${time}`;
}

// How fast sound was made, from the start of its turn. Too little sound says nothing. A request that listens
// makes none, so it's in none of the numbers and charts about speaking.
const speed = (r) => r.speaking_ms > 0 && r.sound_seconds >= 0.1 ? r.sound_seconds * 1000 / r.speaking_ms : null;
const listens = (r) => r.kind === 'listen';
// Seconds of a recording heard in each second.
const hearing = (r) => r.listening_ms > 0 && r.heard_seconds >= 0.1 ? r.heard_seconds * 1000 / r.listening_ms : null;

function median(list) {
  if (!list.length) return null;
  const s = [...list].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

const state = (icon, kind, text) => make('span', { className: `state ${kind}`, 'data-icon': icon }, text);
const ENDS = {
  done: ['✓', 'good', 'Done'],
  left: ['–', '', 'Client left'],
  refused: ['!', 'warning', 'Refused'],
  failed: ['✕', 'critical', 'Failed'],
};
const colour = (model) => {
  const i = coloured.indexOf(model);
  return `s${i < 0 ? 3 : i}`;
};

// ---------------------------------------------------------------- asking the server

async function ask() {
  if (asking) return;
  asking = true;
  clearTimeout(timer);
  let again = EVERY;
  try {
    const after = done.length ? done[done.length - 1].number : 0;
    const headers = key ? { Authorization: `Bearer ${key}` } : {};
    const answer = await fetch(`/dashboard/data?after=${after}`, { headers, signal: AbortSignal.timeout(10000) });
    if (answer.status === 401 || answer.status === 403) {
      const why = !key ? '' : answer.status === 401 ? "This key isn't valid."
        : "This key isn't allowed to open the dashboard.";
      lock(why);
      return;
    }
    if (!answer.ok) throw new Error(`the server answered ${answer.status}`);
    const data = await answer.json();
    if (started !== data.started) {
      const restarted = started !== null;
      started = data.started;
      done = [];
      coloured = [];
      sent.clear();
      logged = [];
      if (restarted) {
        outcome = restarting;
        restarting = false;
        again = 0; // the numbers begin again, so ask for all of them
        return;
      }
    }
    show(data);
  } catch (e) {
    if (heard === null) {
      lock(`The server can't be reached: ${e.message}`);
      return;
    }
    $('offline').textContent = restarting ? 'Syrinx is starting again.' : `The server can't be reached. This is how it was at ${clock(heard, true)}.`;
    $('offline').hidden = false;
  } finally {
    asking = false;
    if (!$('page').hidden || again === 0) timer = setTimeout(ask, again);
  }
}

function lock(why) {
  key = null;
  sessionStorage.removeItem('key');
  started = heard = null;
  done = [];
  known.clear();
  latest = drawn = plotted = chosen = null;
  sent.clear();
  logged = [];
  samples.clear();
  restarting = outcome = false;
  for (const id of ['log', 'body', 'items', 'text', 'paint', 'rows']) $(id).replaceChildren();
  $('text').value = '';
  if ($('editor').open) $('editor').close();
  $('models').replaceChildren();
  $('menu').replaceChildren();
  $('control').open = false;
  admin = false;
  forget();
  for (const id of ['to-keys', 'gear', 'clear']) $(id).hidden = true;
  $('key-rows').replaceChildren();
  $('page').hidden = true;
  $('tip').hidden = true;
  $('lock').hidden = false;
  $('refused').textContent = why;
  $('key').value = '';
  $('key').focus();
}

$('unlock').addEventListener('submit', (e) => {
  e.preventDefault();
  key = $('key').value.trim();
  // A header can't hold anything else.
  if (!/^[\x21-\x7e]+$/.test(key)) return lock("This key isn't valid.");
  sessionStorage.setItem('key', key);
  ask();
});
$('leave').addEventListener('click', () => lock(''));
document.addEventListener('visibilitychange', () => {
  if (document.hidden) clearTimeout(timer);
  else if (!$('page').hidden) ask();
});

// ---------------------------------------------------------------- pages

const PAGES = ['console', 'requests', 'keys'];
const TABS = ['requests', 'stats', 'models', 'hardware', 'logs'];

function turn() {
  let [page, sub] = location.hash.slice(2).split('/');
  if (!PAGES.includes(page) || (page === 'keys' && !admin)) page = PAGES[0];
  if (page === 'console' && !TABS.includes(sub)) sub = TABS[0];
  for (const p of PAGES) $(`page-${p}`).hidden = p !== page;
  for (const t of TABS) $(`tab-${t}`).hidden = t !== sub;
  $('log-filter').hidden = sub !== 'logs';
  for (const a of document.querySelectorAll('header a, a[href^="#/console/"]')) {
    if (a.hash === `#/${page}` || a.hash === `#/${page}/${sub}`) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
  chosen = page === 'requests' && Number(sub) || null;
  document.title = page === 'requests' ? 'Syrinx requests' : 'Syrinx';
  $('tip').hidden = true;
  if ($('page').hidden) return;
  if (page === 'keys') listKeys();
  else forget(); // a new key isn't left lying around
  render();
}
addEventListener('hashchange', () => {
  $('notice').hidden = true;
  turn();
});

// What is on the open page. The rest is filled in when it's opened.
function render() {
  if (!latest) return;
  if (!$('page-console').hidden) {
    hero();
    if (!$('tab-requests').hidden) table();
    if (!$('tab-stats').hidden) lists();
    if (!$('tab-hardware').hidden) hardware(latest);
    if (!$('tab-logs').hidden) readLog();
  }
  if (!$('page-requests').hidden) list();
  history();
}

// The menu closes like any other.
document.addEventListener('click', (e) => {
  if (!$('control').contains(e.target)) $('control').open = false;
});
$('control').addEventListener('keydown', (e) => {
  if (e.key !== 'Escape') return;
  $('control').open = false;
  $('control').querySelector('summary').focus();
});

// ---------------------------------------------------------------- what is shown

function show(data) {
  now = Date.parse(data.now);
  heard = now;
  const first = $('page').hidden;
  $('lock').hidden = true;
  $('page').hidden = false;
  $('key').value = '';
  $('offline').hidden = true;
  $('leave').hidden = !key;
  latest = data;
  sample(data);
  $('version').textContent = `v${data.version}`;

  const names = data.engines.map((e) => e.id);
  if (names.join() !== models.join()) {
    models = names;
    $('model').replaceChildren(make('option', { value: '' }, 'All models'),
      ...names.map((n) => make('option', { value: n }, n)));
  }
  if (admin !== data.admin) {
    admin = data.admin;
    for (const id of ['to-keys', 'gear', 'clear']) $(id).hidden = !admin;
    turn();
  }
  const kept = data.engines.map(model);
  if (kept.some((m, i) => $('models').children[i] !== m.cells)) {
    $('models').replaceChildren(...kept.map((m) => m.cells));
    $('menu').replaceChildren(...kept.map((m) => m.item));
  }
  control(data.engines);
  $('running').textContent = data.requests.active.length ? ` (${data.requests.active.length})` : '';
  $('now').replaceChildren(...busy(data));

  $('gear').classList.toggle('differs', data.config_changed);
  $('gear').title = data.config_changed ? 'Settings (the file differs from what runs now)' : 'Settings';
  if (outcome) {
    outcome = false;
    tell(data.config_changed ? "Syrinx started again, but the new settings didn't work, so it still uses the ones from before. The log says why."
      : 'Syrinx started again with the settings in the file.');
  }
  bottom(data);

  const fresh = data.requests.recent;
  done = done.concat(fresh).filter((r) => r.number >= data.requests.oldest);
  for (const r of fresh) {
    if (r.model && coloured.length < 3 && !coloured.includes(r.model)) coloured.push(r.model);
  }
  if (first) turn();
  else render();
}

const doing = (e) => ({
  ready: ['●', 'good', 'Ready'],
  starting: ['◌', 'busy', 'Loading'],
  stopped: ['○', '', 'Not loaded'],
  failed: ['✕', 'critical', 'Failed'],
}[e.status.state]);

// A model has a row in the menu and one on its page, each with a button that does the same.
function model(e) {
  let m = known.get(e.id);
  if (!m) {
    const button = () => {
      const b = make('button', { type: 'button' });
      b.addEventListener('click', () => press(e.id, m));
      return b;
    };
    const said = () => make('span', { className: 'said', role: 'alert' });
    m = { buttons: [button(), button()], said: [said(), said()], waits: false };
    m.state = make('span');
    m.item = make('li', {}, make('b', {}, e.id), m.state, m.buttons[0], m.said[0]);
    m.cells = make('tr');
    m.last = make('td', { className: 'n' }, m.buttons[1]);
    known.set(e.id, m);
  }
  const s = e.status;
  const on = s.state === 'ready';
  m.does = on ? 'unload' : 'load';
  for (const b of m.buttons) {
    b.hidden = !admin;
    b.textContent = on ? 'Unload' : 'Load';
    b.setAttribute('aria-label', `${b.textContent} ${e.id}`);
    b.disabled = m.waits || s.state === 'starting' || s.state === 'failed';
  }
  m.state.replaceChildren(state(...doing(e)));

  const place = { cpu: 'CPU', gpu: 'GPU', auto: e.gpu_memory ? 'GPU' : 'its own choice' }[s.place] ?? none;
  const wrong = s.why ?? (s.fault && `Last problem, ${clock(Date.parse(s.fault.at), true)}: ${s.fault.what}`);
  const more = (text) => text ? make('span', { className: 'why' }, text) : null;
  const cells = [
    make('td', {}, make('b', {}, e.id), make('span', { className: 'quiet' }, e.default ? `${e.adapter}, default` : e.adapter)),
    make('td', {}, state(...doing(e)), on ? make('span', { className: 'quiet' }, ` for ${span((now - Date.parse(s.ready_since)) / 1000)}`) : null,
      more(wrong), s.broke ? more(`Started again after breaking ${plural(s.broke, 'time')}`) : null, m.said[1]),
    make('td', {}, place),
    make('td', { className: 'n' }, on ? size(e.memory) : none, on && e.gpu_memory ? more(`${size(e.gpu_memory)} on the GPU`) : null),
    make('td', { className: 'n' }, s.voices === null ? none : String(s.voices)),
    make('td', { className: 'n' }, String(e.slots)),
    make('td', { className: 'n' }, String(s.waiting)),
    make('td', {}, e.on_demand ? 'While in use' : s.state === 'stopped' ? 'From the next request' : 'Always'),
  ];
  // The last cell stays where it is, so that its button can be pressed while the rest changes.
  while (m.cells.firstChild && m.cells.firstChild !== m.last) m.cells.firstChild.remove();
  if (!m.last.parentNode) m.cells.append(m.last);
  m.last.before(...cells);
  return m;
}

// The top bar names the loaded model, or counts them when there are several.
function control(engines) {
  const are = (state) => engines.filter((e) => e.status.state === state);
  const [ready, starting, failed] = [are('ready'), are('starting'), are('failed')];
  const words = [];
  const alone = !starting.length && !failed.length;
  if (ready.length) words.push(ready.length > 1 ? `${ready.length} models loaded` : alone ? ready[0].id : `${ready[0].id} loaded`);
  if (starting.length) words.push(starting.length === 1 ? `loading ${starting[0].id}` : `${starting.length} loading`);
  if (failed.length) words.push(failed.length === 1 ? `${failed[0].id} failed` : `${failed.length} failed`);
  const [icon, kind] = doing(failed[0] ?? starting[0] ?? ready[0] ?? engines[0]);
  $('loaded').className = `state ${kind}`;
  $('loaded').dataset.icon = icon;
  $('loaded').textContent = words.join(', ') || 'No model loaded';
}

function busy(data) {
  const active = data.requests.active;
  if (!active.length) return [make('span', { className: 'quiet' }, 'Queue empty · nothing is being spoken or listened to')];
  const row = (r) => {
    const doing = state(...nowDoing(r));
    const age = (now - Date.parse(r.at)) / 1000;
    const cells = [doing, r.key, r.voice ?? none, r.model ?? none];
    return opens(r, ...cells.map((c) => make('td', {}, c)),
      make('td', { className: 'n' }, listens(r) ? none : r.chars.toLocaleString()),
      make('td', { className: 'n' }, span(Math.max(0, age))),
      make('td', { className: 'n' }, sound(r) ? span(sound(r)) : none));
  };
  const head = ['Doing', 'Key', 'Voice', 'Model'].map((t) => make('th', {}, t))
    .concat(['Characters', 'Asked', 'Sound'].map((t) => make('th', { className: 'n' }, t)));
  return [make('div', { className: 'scroll' },
    make('table', { className: 'rows' }, make('thead', {}, make('tr', {}, ...head)), make('tbody', {}, ...active.map(row))))];
}

// ---------------------------------------------------------------- buttons

async function send(method, path, body) {
  const headers = { Authorization: `Bearer ${key}` };
  if (body) headers['Content-Type'] = 'application/json';
  const answer = await fetch(path, { method, headers, body: body && JSON.stringify(body), signal: AbortSignal.timeout(20000) });
  const said = await answer.json().catch(() => ({}));
  if (!answer.ok) throw new Error(said.error?.message ?? `the server answered ${answer.status}`);
  return said;
}

async function press(id, m) {
  m.waits = true;
  for (const b of m.buttons) b.disabled = true;
  for (const s of m.said) s.textContent = '';
  try {
    await send('POST', `/dashboard/models/${encodeURIComponent(id)}/${m.does}`);
  } catch (e) {
    for (const s of m.said) s.textContent = e.message;
  }
  m.waits = false;
  ask();
}

async function listKeys() {
  try {
    const { keys } = await send('GET', '/dashboard/keys');
    $('key-rows').replaceChildren(...keys.map((k) => make('tr', {}, make('td', {}, k.name), make('td', {}, k.permissions.join(', ')),
      make('td', {}, clock(Date.parse(k.created))), make('td', {}, k.used ? clock(Date.parse(k.used)) : 'never'),
      make('td', { className: 'n' }, k.own ? make('span', { className: 'quiet' }, 'the one you use now') : revoker(k)))));
  } catch (e) {
    $('keys-said').textContent = `The keys can't be listed: ${e.message}`;
  }
}

// Whatever uses a revoked key stops working at once, so it takes a second press.
function revoker(k) {
  const button = make('button', { type: 'button', 'aria-label': `Revoke ${k.name}` }, 'Revoke');
  let sure = false;
  button.addEventListener('blur', () => {
    sure = false;
    button.textContent = 'Revoke';
  });
  button.addEventListener('click', async () => {
    if (!sure) {
      sure = true;
      button.textContent = 'Revoke for good?';
      return;
    }
    $('keys-said').textContent = '';
    try {
      await send('DELETE', `/dashboard/keys/${encodeURIComponent(k.id)}`);
      if ($('made-for').textContent === k.name) forget();
    } catch (e) {
      $('keys-said').textContent = `${k.name} wasn't revoked: ${e.message}`;
    }
    listKeys();
  });
  return button;
}

function forget() {
  $('secret').value = '';
  $('made').hidden = true;
  $('copy').textContent = 'Copy';
}

$('make').addEventListener('submit', async (e) => {
  e.preventDefault();
  $('keys-said').textContent = '';
  forget();
  const permissions = [...document.querySelectorAll('#make input:checked')].map((i) => i.value);
  try {
    const made = await send('POST', '/dashboard/keys', { name: $('name').value, permissions });
    $('made-for').textContent = made.name;
    $('secret').value = made.key;
    $('made').hidden = false;
    $('make').reset();
    $('secret').select();
  } catch (e) {
    $('keys-said').textContent = `No key was made: ${e.message}`;
  }
  listKeys();
});
$('hide').addEventListener('click', forget);
async function copyText(text, button, field) {
  let copied = false;
  try {
    await navigator.clipboard.writeText(text);
    copied = true;
  } catch {
    // Browsers only offer the clipboard over HTTPS. This older way also works without.
    const box = field ?? make('textarea', { value: text, className: 'away' });
    if (!field) document.body.append(box);
    box.select();
    copied = document.execCommand('copy');
    if (!field) box.remove();
  }
  button.textContent = copied ? 'Copied' : 'Press Ctrl+C';
}
$('copy').addEventListener('click', () => copyText($('secret').value, $('copy'), $('secret')));

// ---------------------------------------------------------------- the console

const tell = (text) => {
  $('notice').textContent = text;
  $('notice').hidden = false;
};
const pairs = (list) => list.flatMap(([k, v, more]) => [make('dt', {}, k),
  make('dd', {}, v, more ? make('span', {}, ` ${more}`) : null)]);
const failed = (r) => r.end === 'failed' || r.end === 'refused';
const latency = (r) => r.first_sound_ms === null ? null : r.first_sound_ms / 1000;
const open = (r) => { location.hash = `#/requests/${r.id}`; };

// How long someone waited for the text, with the wait for its turn. In a live session, for the first of it.
const answered = (r) => r.live ? (r.first_text_ms === null ? null : r.first_text_ms / 1000)
  : r.listening_ms === null ? null : (r.waited_ms + r.listening_ms) / 1000;
const recorded = (r) => `${r.heard_seconds.toFixed(1)} s ${r.live ? 'live' : 'recording'}`;

// The top of the console: a row for speaking and one for listening, each with what counts for it.
const SIDES = [
  {
    id: 'speak', mine: (r) => !listens(r), rate: speed, soon: latency, long: (r) => r.sound_seconds, shape: pipes, mark: 1,
    nothing: 'Nothing has been spoken yet', doing: 'speaking', names: (r) => `${r.model} · ${r.voice}`,
    amount: (r, t) => `from ${plural(r.chars, 'character')} · ${span(t.sound_seconds)} in all`,
    labels: ['Speed of the last requests', 'Time to first sound of the last requests'],
  },
  {
    id: 'listen', mine: listens, rate: hearing, soon: answered, long: (r) => r.heard_seconds, shape: waves,
    nothing: 'Nothing has been listened to yet', doing: 'listening', names: (r) => r.model,
    amount: (r, t) => `${span(t.heard_seconds)} in all`,
    labels: ['Listening speed of the last recordings', 'Time to text of the last recordings'],
  },
];
// A row for what no model here does would stay empty.
const does = (side) => latest.engines.some((e) => e.listens === (side.id === 'listen')) || done.some((r) => side.mine(r) && side.rate(r) !== null);

function hero() {
  // Drawn again only for a new request, so that what the mouse points at stays.
  const shown = SIDES.filter(does);
  const last = `${done.length ? done[done.length - 1].number : 0} ${done.length} ${shown.map((s) => s.id)}`;
  const again = plotted !== last;
  plotted = last;
  for (const side of SIDES) $(side.id).hidden = !shown.includes(side);
  $('page-console').classList.toggle('both', shown.length > 1);
  for (const side of shown) {
    const put = (id, text) => { $(`${side.id}-${id}`).textContent = text; };
    const active = latest.requests.active.filter(side.mine);
    // Speaking has numbers while it goes on. Listening has them when it's done.
    const live = active.filter((r) => side.rate(r) !== null).pop();
    const ended = done.filter((r) => side.mine(r) && side.rate(r) !== null);
    const r = live ?? ended[ended.length - 1];
    for (const id of ['fast', 'soon', 'long']) put(`${id}-when`, live ? 'now' : 'last request');
    $(side.id).classList.toggle('none', !r);
    const rate = r && side.rate(r);
    put('fast-big', r ? rate.toFixed(rate < 10 ? 2 : 1) : none);
    put('soon-big', (r && side.soon(r))?.toFixed(2) ?? none);
    put('long-big', r ? side.long(r).toFixed(1) : none);
    const busy = active.filter((r) => r.waited_ms !== null).length;
    const waiting = active.length - busy;
    put('doing', [busy ? `${busy} ${side.doing}` : '', waiting ? `${waiting} waiting` : ''].filter(Boolean).join(' · ') || 'idle');
    put('fast-facts', r ? side.names(r) : side.nothing);
    put('soon-facts', r?.live ? 'from its first sound to its first text' : r ? `of which ${seconds(r.waited_ms)} waiting for its turn` : '');
    put('long-facts', r ? side.amount(r, latest.requests.totals) : '');
    if (!again) continue;
    line($(`${side.id}-fast-plot`), ended.slice(-60), side.rate, times, side.labels[0], side.mark);
    line($(`${side.id}-soon-plot`), ended.filter((r) => side.soon(r) !== null).slice(-60), side.soon, (v) => `${v.toFixed(2)} s`, side.labels[1]);
    side.shape($(`${side.id}-long-plot`), ended.slice(-24));
  }
}

const about = (r) => listens(r) ? [r.model, `${clock(Date.parse(r.at), true)}, ${recorded(r)}`]
  : [`${r.model}, ${r.voice}`, `${clock(Date.parse(r.at), true)}, ${plural(r.chars, 'character')}`];

// Point at a request, or go through them with the arrows; a click or Enter opens it.
function pointing(svg, points, on, tellIt) {
  let at = null;
  const pick = (p) => {
    at = p;
    on(p);
    if (!p) return untip();
    const box = svg.getBoundingClientRect();
    tip(box.left + p.x, box.top + p.y, tellIt(p), ...about(p.r));
  };
  svg.addEventListener('pointermove', (e) => {
    const x = e.clientX - svg.getBoundingClientRect().left;
    pick(points.reduce((a, b) => Math.abs(b.x - x) < Math.abs(a.x - x) ? b : a));
  });
  svg.addEventListener('pointerleave', () => pick(null));
  svg.addEventListener('blur', () => pick(null));
  svg.addEventListener('click', () => at && open(at.r));
  svg.setAttribute('tabindex', '0');
  svg.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && at) open(at.r);
    const step = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!step) return;
    e.preventDefault();
    pick(points[Math.max(0, Math.min(points.length - 1, at ? points.indexOf(at) + step : points.length - 1))]);
  });
}

// One point for each request, whatever time there was between them.
function line(box, list, value, write, label, mark) {
  if (!list.length) return box.replaceChildren();
  const w = Math.max(200, box.clientWidth);
  const h = box.clientHeight;
  const top = niceSteps(Math.max(...list.map(value), mark ?? 0), 4).pop();
  const y = (v) => h - 2 - v / top * (h - 24);
  const step = (w - 12) / Math.max(1, list.length - 1);
  const points = list.map((r, i) => ({ r, v: value(r), x: list.length === 1 ? w / 2 : 6 + i * step }));
  for (const p of points) p.y = y(p.v);
  const path = points.map((p, i) => `${i ? 'L' : 'M'}${p.x.toFixed(1)},${p.y.toFixed(1)}`).join('');
  const svg = draw('svg', { viewBox: `0 0 ${w} ${h}`, role: 'group', 'aria-label': label });
  svg.append(draw('text', { x: w - 2, y: 12, 'text-anchor': 'end' }, write(top)),
    draw('line', { x1: 0, x2: w, y1: h - 2, y2: h - 2, class: 'base' }));
  if (mark !== undefined) {
    svg.append(draw('line', { x1: 0, x2: w, y1: y(mark), y2: y(mark), class: 'mark' }),
      draw('text', { x: 2, y: y(mark) + 15, class: 'behind' }, 'real time'));
  }
  if (points.length > 1) {
    svg.append(draw('path', { class: 'area', d: `${path}V${h - 2}H${points[0].x}Z` }), draw('path', { class: 'trace', d: path }));
  }
  const dot = draw('circle', { r: 5, class: 'spot' });
  const rest = points[points.length - 1];
  const place = (p) => { dot.setAttribute('cx', p.x); dot.setAttribute('cy', p.y); };
  place(rest);
  svg.append(dot);
  pointing(svg, points, (p) => place(p ?? rest), (p) => write(p.v));
  box.replaceChildren(svg);
}

// The syrinx: a pipe for each request, as long as the sound that came out of it.
function pipes(box, list) {
  if (!list.length) return box.replaceChildren();
  const w = Math.max(200, box.clientWidth);
  const h = box.clientHeight;
  const most = Math.max(...list.map((r) => r.sound_seconds));
  const step = Math.min(30, w / list.length);
  const wide = step - 3;
  const from = (w - step * list.length) / 2;
  const svg = draw('svg', { viewBox: `0 0 ${w} ${h}`, role: 'group', 'aria-label': 'Sound made for the last requests' });
  const points = list.map((r, i) => {
    const long = Math.max(wide, r.sound_seconds / most * (h - 26));
    const x = from + i * step + 1.5;
    const round = wide / 2;
    const pipe = draw('path', { class: 'pipe', d: `M${x},22V${22 + long - round}a${round},${round} 0 0 0 ${wide},0V22Z` });
    svg.append(pipe);
    return { r, pipe, x: x + wide / 2, y: 22 + long };
  });
  // What holds them together
  svg.append(draw('rect', { class: 'band', x: from - 3, y: 32, width: step * list.length + 6, height: 5, rx: 2.5 }),
    draw('text', { x: w - 2, y: 12, 'text-anchor': 'end' }, `longest ${most.toFixed(1)} s`));
  pointing(svg, points, (p) => { for (const q of points) q.pipe.classList.toggle('on', q === p); }, (p) => `${p.r.sound_seconds.toFixed(1)} s of sound`);
  box.replaceChildren(svg);
}

// A recording for each request, drawn like the sound in a recorder: the longer it was, the taller.
function waves(box, list) {
  if (!list.length) return box.replaceChildren();
  const w = Math.max(200, box.clientWidth);
  const h = box.clientHeight;
  const most = Math.max(...list.map((r) => r.heard_seconds));
  const step = Math.min(30, w / list.length);
  const wide = Math.min(12, step - 3);
  const from = (w - step * list.length) / 2;
  const middle = 20 + (h - 22) / 2;
  const svg = draw('svg', { viewBox: `0 0 ${w} ${h}`, role: 'group', 'aria-label': 'Length of the last recordings' });
  svg.append(draw('line', { x1: 0, x2: w, y1: middle, y2: middle, class: 'base' }),
    draw('text', { x: w - 2, y: 12, 'text-anchor': 'end' }, `longest ${most.toFixed(1)} s`));
  const points = list.map((r, i) => {
    const long = Math.max(wide, r.heard_seconds / most * (h - 22));
    const x = from + (i + .5) * step;
    const pipe = draw('rect', { class: 'pipe', x: x - wide / 2, y: middle - long / 2, width: wide, height: long, rx: wide / 2 });
    svg.append(pipe);
    return { r, pipe, x, y: middle - long / 2 };
  });
  pointing(svg, points, (p) => { for (const q of points) q.pipe.classList.toggle('on', q === p); }, (p) => `${p.r.heard_seconds.toFixed(1)} s`);
  box.replaceChildren(svg);
}

// A row that opens its request. The ID in it is a link, for the keyboard.
function opens(r, ...cells) {
  const row = make('tr', {}, ...cells);
  row.addEventListener('click', (e) => { if (!e.target.closest('a') && !String(getSelection())) open(r); });
  return row;
}

// How long the sound is that it made or heard, and whose voice it is.
const sound = (r) => listens(r) ? r.heard_seconds : r.sound_seconds;
const who = (r) => r.live ? 'listens live' : listens(r) ? 'listens' : r.voice ?? none;

function table() {
  const last = `${done.length ? done[done.length - 1].number : 0} ${done.length} ${rows}`;
  if ($('rows').dataset.last === last && $('rows').children.length) return;
  $('rows').dataset.last = last;
  $('rows').replaceChildren(...done.slice(-rows).reverse().map((r) => opens(r,
    make('td', {}, clock(Date.parse(r.at), true)), make('td', {}, make('a', { href: `#/requests/${r.id}` }, `r_${r.id}`)),
    make('td', {}, state(...ENDS[r.end])),
    make('td', {}, r.model ?? none), make('td', { className: listens(r) ? 'quiet' : '' }, who(r)), make('td', {}, r.key),
    ...[listens(r) ? none : r.chars.toLocaleString(), seconds(r.waited_ms), seconds(r.first_sound_ms),
      sound(r) ? `${sound(r).toFixed(1)} s` : none, times(speed(r) ?? hearing(r)), seconds(r.took_ms)]
      .map((v) => make('td', { className: 'n' }, v)))));
  if (!done.length) $('rows').append(make('tr', {}, make('td', { colSpan: 12, className: 'quiet' }, 'No requests yet.')));
  $('more').hidden = done.length <= rows;
}

function lists() {
  const spoke = done.filter((r) => speed(r) !== null);
  const r = spoke[spoke.length - 1];
  const top = (value) => spoke.length ? spoke.reduce((a, b) => value(b) > value(a) ? b : a) : null;
  const [fast, soon, long] = [top(speed), top((r) => -r.first_sound_ms), top((r) => r.sound_seconds)];
  const heard = done.filter((r) => hearing(r) !== null);
  const h = heard[heard.length - 1];
  const best = (value) => heard.reduce((a, b) => value(b) > value(a) ? b : a);
  const [speaks, hears] = SIDES.map(does);
  $('last-spoken').hidden = !speaks;
  $('last-heard').hidden = !hears;
  $('last-listen').replaceChildren(...pairs([
    ['Speed', times(h ? hearing(h) : null)], ['Time to text', seconds(h && answered(h) !== null ? answered(h) * 1000 : null)], ['Wait', seconds(h?.waited_ms)],
    ['Recording', h ? span(h.heard_seconds) : none], ['Model', h?.model ?? none],
  ]));
  $('last').replaceChildren(...pairs([
    ['Speed', times(r ? speed(r) : null)], ['First sound', seconds(r?.first_sound_ms)], ['Wait', seconds(r?.waited_ms)],
    ['Sound', r ? span(r.sound_seconds) : none], ['Characters', r ? r.chars.toLocaleString() : none], ['Model', r?.model ?? none],
  ]));
  const by = (r) => r ? `${r.model}, r_${r.id}` : '';
  $('best').replaceChildren(...pairs([
    ['Speed', times(fast && speed(fast)), by(fast)], ['First sound', seconds(soon?.first_sound_ms), by(soon)],
    ['Longest sound', long ? span(long.sound_seconds) : none, by(long)],
    ...h ? [[hearing, 'Listening speed', (r) => times(hearing(r))], [(r) => -(answered(r) ?? Infinity), 'Time to text', (r) => seconds(answered(r) === null ? null : answered(r) * 1000)],
      [(r) => r.heard_seconds, 'Longest recording', (r) => span(r.heard_seconds)]]
      .map(([value, name, write]) => [name, write(best(value)), by(best(value))]) : [],
  ]));
  const t = latest.requests.totals;
  $('counting').textContent = `since ${clock(Date.parse(latest.counting_since))}`;
  $('totals').replaceChildren(...pairs([
    ['Requests', t.requests.toLocaleString()], ['Sound', span(t.sound_seconds)], ['Characters', t.chars.toLocaleString()],
    ['Mean speed', times(t.speaking_ms ? t.sound_seconds * 1000 / t.speaking_ms : null)],
    ['Listened to', span(t.heard_seconds)], ['Mean listening speed', times(t.listening_ms ? t.heard_seconds * 1000 / t.listening_ms : null)],
    ['Failed', t.failed.toLocaleString()], ['Refused', t.refused.toLocaleString()],
  ]));
}

function bottom(data) {
  const { last, warnings } = data.log;
  $('newest').replaceChildren(...last ? [clock(Date.parse(last.at), true), make('span', {}, last.engine ?? 'syrinx'), last.text] : []);
  $('newest').className = last && last.level !== 'info' ? 'warn' : '';
  const t = data.requests.totals;
  $('sums').textContent = `${plural(t.requests, 'request')} · ${span(t.sound_seconds)} of sound · ${plural(t.chars, 'character')}${t.heard_seconds ? ` · ${span(t.heard_seconds)} listened to` : ''}`;
  $('n-requests').textContent = done.length + data.requests.recent.length || '';
  $('n-models').textContent = data.engines.length;
  $('n-hardware').textContent = data.gpus.length ? plural(data.gpus.length, 'GPU') : '';
  $('n-logs').textContent = warnings ? `${warnings.toLocaleString()} warn` : '';
}

// ---------------------------------------------------------------- hardware

// The page itself remembers how it was while it has been open.
function sample(data) {
  const add = (name, value) => {
    if (value === null || value === undefined) return;
    const list = samples.get(name) ?? samples.set(name, []).get(name);
    list.push(value);
    if (list.length > 150) list.shift();
  };
  add('cpu', data.processor.busy === null ? null : data.processor.busy * 100);
  data.gpus.forEach((g, i) => {
    add(`${i} Load`, g.busy_percent);
    add(`${i} Power`, g.power);
    add(`${i} Temp`, g.temperature);
  });
}

function spark(key, name, unit, max, more) {
  const list = samples.get(key) ?? [];
  if (!list.length) return null;
  const [w, h] = [300, 56];
  const x = (i) => list.length < 2 ? 0 : i / (list.length - 1) * w;
  const y = (v) => h - 1 - Math.min(1, v / max) * (h - 4);
  const path = list.length < 2 ? `M0,${y(list[0])}H${w}` : list.map((v, i) => `${i ? 'L' : 'M'}${x(i).toFixed(1)},${y(v).toFixed(1)}`).join('');
  const svg = draw('svg', { viewBox: `0 0 ${w} ${h}`, preserveAspectRatio: 'none', role: 'img',
    'aria-label': `${name} from ${Math.min(...list).toFixed(0)} to ${Math.max(...list).toFixed(0)} ${unit}` });
  svg.append(draw('path', { class: 'area', d: `${path}V${h}H0Z` }), draw('path', { class: 'trace', d: path }));
  const mean = list.reduce((a, b) => a + b, 0) / list.length;
  return make('div', { className: 'spark' }, make('div', { className: 'bar' },
    make('span', {}, name, make('span', { className: 'mono' }, ` Avg ${mean.toFixed(0)} · Max ${Math.max(...list).toFixed(0)}`)),
    make('b', { className: 'mono' }, list[list.length - 1].toFixed(0), make('span', {}, more ?? unit))), svg);
}

// A bar of parts, with their names below. What is free is the empty rest.
function shares(name, total, parts, free) {
  const look = (n, i) => `p${n === 'Other' ? 3 : Math.min(i, 2)}`;
  const bar = make('div', { className: 'shares', role: 'img',
    'aria-label': [...parts, ['Free', free]].map(([n, v]) => `${n} ${size(v)}`).join(', ') });
  parts.forEach(([n, v], i) => {
    const part = make('i', { className: look(n, i) });
    part.style.width = `${(v / total * 100).toFixed(2)}%`;
    bar.append(part);
  });
  return make('div', { className: 'memory' },
    make('div', { className: 'bar' }, make('h2', {}, name), make('span', { className: 'mono quiet' }, `${size(total - free)} of ${size(total)}`)), bar,
    make('div', { className: 'names' }, ...parts.map(([n, v], i) => make('span', {}, make('i', { className: look(n, i) }), n, make('b', {}, size(v)))),
      make('span', {}, 'Free', make('b', {}, size(free)))));
}

function hardware(data) {
  const models = (field, used) => {
    const parts = data.engines.filter((e) => e[field]).map((e) => [e.id, e[field]]);
    // Memory that two programs share counts for both, so together they can seem to have more than is used.
    const theirs = parts.reduce((a, p) => a + p[1], 0);
    if (theirs > used) for (const p of parts) p[1] *= used / theirs;
    return theirs < used ? [...parts, ['Other', used - theirs]] : parts;
  };
  const mhz = (v) => v === null ? none : `${v.toLocaleString()} MHz`;
  $('cards').parentNode.classList.toggle('bare', !data.gpus.length);
  $('cards').replaceChildren(...data.gpus.map((g, i) => make('section', {},
    make('div', { className: 'bar' }, make('h3', {}, `GPU ${i} · ${g.name.replace(/^NVIDIA (GeForce )?/, '')}`)),
    make('div', { className: 'sparks' }, spark(`${i} Load`, 'Load', '%', 100),
      spark(`${i} Power`, 'Power', 'W', g.power_limit ?? 300, g.power_limit ? ` / ${g.power_limit.toFixed(0)} W` : ' W'), spark(`${i} Temp`, 'Temp', '°C', 100, ' °C')),
    g.total ? shares('VRAM', g.total, data.gpus.length === 1 ? models('gpu_memory', g.used ?? 0) : [['Used', g.used ?? 0]], g.total - (g.used ?? 0)) : null,
    make('dl', { className: 'small' }, ...[['Clock', mhz(g.clock)], ['Memory clock', mhz(g.memory_clock)], ['Driver', g.driver ?? none]]
      .map((p) => make('div', {}, ...pairs([p])))))));
  if (!data.gpus.length) $('cards').append(make('p', { className: 'quiet' }, 'No NVIDIA card was found. Syrinx asks nvidia-smi.'));
  const m = data.memory;
  const own = [['Processor cores', String(data.processor.cores ?? none)], ['Syrinx has run for', span((now - Date.parse(data.started)) / 1000)], ['Version', data.version]];
  $('machine').replaceChildren(...[make('h2', {}, data.processor.name ?? 'Processor'), spark('cpu', 'Load', '%', 100),
    m ? shares('Memory', m.total, models('memory', m.total - m.free), m.free) : null,
    make('dl', { className: 'small' }, ...own.map((p) => make('div', {}, ...pairs([p]))))].filter(Boolean));
}

// ---------------------------------------------------------------- the log

async function readLog() {
  if (reading) return;
  reading = true;
  const from = started;
  try {
    const after = logged.length ? logged[logged.length - 1].number : 0;
    const headers = key ? { Authorization: `Bearer ${key}` } : {};
    const answer = await fetch(`/dashboard/logs?after=${after}`, { headers, signal: AbortSignal.timeout(10000) });
    if (!answer.ok) return;
    const { lines } = await answer.json();
    if (from !== started) return; // it began again in the meantime
    logged = logged.concat(lines).slice(-1000);
    writeLog();
  } catch {
    // The notice at the top says that the server can't be reached.
  } finally {
    reading = false;
  }
}

function writeLog() {
  const box = $('log');
  const only = $('log-filter').querySelector('[aria-pressed=true]').value;
  const list = only ? logged.filter((l) => l.level === 'warn' || l.level === 'error') : logged;
  const last = `${only} ${list.length ? list[list.length - 1].number : 0} ${list.length}`;
  if (box.dataset.last === last && box.children.length) return;
  box.dataset.last = last;
  // It follows the newest line, unless somebody is reading further up.
  const follows = box.scrollHeight - box.scrollTop - box.clientHeight < 30;
  box.replaceChildren(...list.map((l) => make('div', { className: l.level },
    make('time', {}, clock(Date.parse(l.at), true)), make('span', {}, l.engine ?? 'syrinx'), make('span', {}, l.text))));
  if (!list.length) box.append(make('div', {}, only ? 'No warnings.' : 'Nothing yet.'));
  if (follows) box.scrollTop = box.scrollHeight;
}

function choice(box, change) {
  box.addEventListener('click', (e) => {
    const button = e.target.closest('button');
    if (!button) return;
    for (const b of box.querySelectorAll('button')) b.setAttribute('aria-pressed', String(b === button));
    change();
  });
}
choice($('log-filter'), () => {
  writeLog();
  $('log').scrollTop = $('log').scrollHeight;
});

// ---------------------------------------------------------------- the requests page

const narrow = matchMedia('(max-width: 800px)');

function found() {
  const words = $('find').value.trim().toLowerCase();
  const which = $('which').querySelector('[aria-pressed=true]').value;
  const all = [...latest.requests.active, ...done].sort((a, b) => b.id - a.id);
  $('n-all').textContent = all.length;
  return all.filter((r) => (which !== 'active' || !r.end) && (which !== 'errors' || failed(r))
    && (!words || [`r_${r.id}`, r.model, r.voice, r.key, r.asked_for, r.kind].some((t) => t?.toLowerCase().includes(words))));
}
const took = (r) => r.took_ms ?? now - Date.parse(r.at);
const nowDoing = (r) => r.end ? ENDS[r.end] : r.first_sound_ms !== null ? ['●', 'good', 'Speaking']
  : r.waited_ms === null ? ['…', '', 'Waiting'] : listens(r) ? ['●', 'good', r.live ? 'Listening live' : 'Listening'] : ['◌', 'busy', 'Starting to speak'];

function list() {
  const items = found();
  const all = [...latest.requests.active, ...done];
  const r = all.find((r) => r.id === chosen) ?? (chosen || narrow.matches ? null : items[0]);
  $('page-requests').classList.toggle('reading', Boolean(chosen));
  const signs = items.map((i) => [i.id, i.end, i.end ? 0 : Math.round(took(i) / 1000), i === r].join()).join(' ');
  if ($('items').dataset.last !== signs) {
    $('items').dataset.last = signs;
    const focused = $('items').contains(document.activeElement);
    $('items').replaceChildren(...items.map((i) => make('li', {}, make('a', { href: `#/requests/${i.id}`, className: i === r ? 'on' : '' },
      make('b', {}, listens(i) ? `Listens${i.live ? ' live' : ''} · ${i.model ?? 'no model'}` : i.voice ? `${i.voice} · ${i.model ?? 'no model'}` : 'no voice'), make('span', {}, seconds(Math.max(0, took(i)))),
      make('span', {}, `${clock(Date.parse(i.at), true)}${(speed(i) ?? hearing(i)) === null ? '' : ` · ${times(speed(i) ?? hearing(i))}`}`),
      !i.end || failed(i) || i.end === 'left' ? state(...nowDoing(i)) : make('span', {}, `r_${i.id}`)))));
    if (focused) $('items').querySelector('.on')?.focus();
  }
  $('detail').hidden = !r;
  $('none').hidden = Boolean(r) || (narrow.matches && !chosen && items.length > 0);
  $('none').textContent = chosen ? `Request r_${chosen} isn't kept any more.` : 'No request to show.';
  if (r) detail(r);
}

function detail(r) {
  shown = r;
  // Of a live session the text is fetched once, when it's all there.
  if (admin && !sent.has(r.id) && !(r.live && !r.end)) fetchSent(r);
  const s = sent.get(r.id);
  const sign = [r.id, r.end, r.end ? 0 : now, part, admin, Boolean(s), s?.why].join();
  if ($('detail').dataset.last === sign) return;
  $('detail').dataset.last = sign;
  $('what').replaceChildren(make('b', {}, r.live ? 'GET /v1/realtime' : `POST /v1/audio/${listens(r) ? 'transcriptions' : 'speech'}`), ...[r.model ?? 'no model', clock(Date.parse(r.at), true)].map((t) => make('span', {}, t)), state(...nowDoing(r)));
  for (const b of $('detail').querySelectorAll('[role=tab]')) b.setAttribute('aria-selected', String(b.value === part));
  $('copy-sent').hidden = part === 'timing' || (part === 'read' && !s?.text);
  $('copy-sent').textContent = 'Copy';
  const told = r.problem ?? (failed(r) ? 'What went wrong is only kept until Syrinx stops.' : null);
  const problem = told ? make('p', { className: 'notice' }, told) : null;
  const why = !admin ? 'Only an admin key can see the text.'
    : listens(r) && !r.live && r.end && r.end !== 'done' ? 'There is no text, because it didn\'t get to the end.' : s ? s.why ?? null
    : listens(r) && !r.end ? r.live ? 'The text comes when the session has ended.' : 'The text comes when it has listened.' : 'Fetching the text.';
  const body = {
    read: () => [make('div', { className: 'message' }, make('h2', {}, listens(r) ? 'What was heard' : 'Text'),
      s?.text ? make('p', { className: 'text' }, s.text) : s?.text === '' ? make('p', { className: 'quiet' }, 'Nobody spoke.') : make('p', { className: 'quiet' }, why))],
    request: () => [make('pre', {}, asked(r))],
    timing: () => [timing(r)],
  }[part]();
  $('body').replaceChildren(...[problem, ...body].filter(Boolean));
  $('facts').replaceChildren(...pairs(listens(r) ? [
    [r.live ? 'Sound' : 'Recording', r.heard_seconds === null ? none : `${r.heard_seconds.toFixed(1)} s`],
    ...r.live ? [['First text', seconds(r.first_text_ms), 'after the first sound']] : [], [r.live ? 'Engine at work' : 'Listening', seconds(r.listening_ms)],
    ['Speed', times(hearing(r)), hearing(r) === null ? null : 'real time'], ['Wait', seconds(r.waited_ms)],
    [r.live ? 'Open' : 'Wall clock', seconds(Math.max(0, took(r)))], ['Status', r.status ? String(r.status) : none],
    ...r.live ? [] : [['Format', r.format ?? none]], ['Key', r.key], ['Request', `r_${r.id}`],
  ] : [
    ['First sound', seconds(r.first_sound_ms)], ['Speed', times(speed(r)), speed(r) === null ? null : 'real time'], ['Wait', seconds(r.waited_ms)],
    ['Sound', r.sound_seconds ? `${r.sound_seconds.toFixed(1)} s` : none], ['Characters', r.chars.toLocaleString()],
    ['Wall clock', seconds(Math.max(0, took(r)))], ['Status', r.status ? String(r.status) : none], ['Format', r.format ?? none],
    ['Voice', r.voice ?? none], ['Key', r.key], ['Request', `r_${r.id}`],
  ]));
}

// The request as it came, with the text only for an admin.
function asked(r) {
  const s = sent.get(r.id);
  if (listens(r)) {
    if (r.live) return JSON.stringify({ sound: `${(r.heard_seconds ?? 0).toFixed(1)} s, not kept`, model: r.asked_for ?? undefined }, null, 2);
    const file = r.heard_seconds === null ? 'a recording, not kept' : `a recording of ${r.heard_seconds.toFixed(1)} s, not kept`;
    return JSON.stringify({ file, model: r.asked_for ?? undefined, response_format: r.format ?? undefined, ...(s?.settings ?? r.settings) }, null, 2);
  }
  return JSON.stringify({ model: r.asked_for ?? undefined, voice: r.voice ?? undefined, response_format: r.format ?? undefined,
    ...(s?.settings ?? r.settings), input: s?.text ?? `${plural(r.chars, 'character')}, not shown` }, null, 2);
}

async function fetchSent(r) {
  sent.set(r.id, null); // once is enough
  try {
    sent.set(r.id, await send('GET', `/dashboard/requests/${r.id}`));
  } catch (e) {
    if (r.end) sent.set(r.id, { why: `The text can't be shown: ${e.message}.` });
    else sent.delete(r.id); // it may not have come in yet
    return;
  }
  if (shown?.id === r.id && !$('page-requests').hidden) list();
}

function timing(r) {
  const all = Math.max(1, took(r));
  const wait = r.waited_ms ?? all;
  const parts = r.live ? [['Session open', 0, all], ['Engine at work', 0, r.listening_ms ?? 0]] : [['Waiting for its turn', 0, wait]];
  if (r.live) {
    if (r.first_text_ms !== null) parts.push(['First sound to first text', 0, r.first_text_ms]);
  } else if (listens(r)) {
    if (r.waited_ms !== null) parts.push(['Listening', wait, r.listening_ms === null ? all : wait + r.listening_ms]);
  } else if (r.waited_ms !== null) parts.push(['Until the first sound', wait, r.first_sound_ms ?? all]);
  if (r.first_sound_ms !== null) parts.push(['Speaking', r.first_sound_ms, Math.max(r.first_sound_ms, wait + (r.speaking_ms ?? 0))]);
  return make('div', { className: 'timing' }, ...parts.map(([name, from, to], i) => {
    const fill = make('i', { className: `p${i}` });
    fill.style.left = `${Math.min(99.5, from / all * 100)}%`;
    fill.style.width = `${Math.max(0.5, Math.min(100, to / all * 100) - from / all * 100)}%`;
    return make('div', {}, make('span', {}, name), make('div', {}, fill), make('b', {}, seconds(Math.max(0, to - from))));
  }), r.first_sound_ms === null ? '' : make('p', { className: 'quiet' }, 'A listener that takes the sound slowly makes speaking last longer.'));
}

$('detail').querySelector('.tabs').addEventListener('click', (e) => {
  if (e.target.getAttribute('role') !== 'tab') return;
  part = e.target.value;
  detail(shown);
});
$('copy-sent').addEventListener('click', () => copyText(part === 'read' ? sent.get(shown.id)?.text ?? '' : asked(shown), $('copy-sent')));
$('find').addEventListener('input', list);
choice($('which'), list);
$('clear').addEventListener('click', async () => {
  try {
    await send('DELETE', '/dashboard/requests');
    done = [];
    sent.clear();
    location.hash = '#/requests';
  } catch (e) {
    tell(`The list wasn't cleared: ${e.message}`);
  }
  ask();
});

addEventListener('keydown', (e) => {
  if (e.ctrlKey || e.metaKey || e.altKey || $('page').hidden || $('editor').open) return;
  if (e.target.matches('input, select, textarea')) {
    if (e.key === 'Escape' && e.target === $('find')) $('find').blur();
    return;
  }
  const number = Number(e.key) - 1;
  if (!$('page-console').hidden) {
    if (TABS[number]) location.hash = `#/console/${TABS[number]}`;
    return;
  }
  if ($('page-requests').hidden) return;
  const tab = ['read', 'request', 'timing'][number];
  const step = { j: 1, ArrowDown: 1, k: -1, ArrowUp: -1 }[e.key];
  if (e.key === '/') {
    e.preventDefault();
    $('find').focus();
  } else if (tab && shown) {
    part = tab;
    detail(shown);
  } else if (e.key === 'c' && !$('copy-sent').hidden && !$('detail').hidden) {
    $('copy-sent').click();
  } else if (step) {
    e.preventDefault();
    const items = found();
    const i = items.findIndex((r) => r.id === shown?.id);
    const next = items[Math.max(0, Math.min(items.length - 1, i + step))];
    if (!next) return;
    open(next);
    setTimeout(() => $('items').querySelector('.on')?.scrollIntoView({ block: 'nearest' }));
  }
});

// ---------------------------------------------------------------- the config file

const file = { text: '', revision: '', locked: null, problem: null, checking: 0, sure: false, busy: false };
const dirty = () => $('text').value !== file.text;

$('gear').addEventListener('click', async () => {
  try {
    const f = await send('GET', '/dashboard/config');
    Object.assign(file, { text: f.text.replaceAll('\r\n', '\n'), revision: f.revision, locked: f.locked, problem: null, sure: false, busy: false });
    $('file').textContent = f.path.split(/[\\/]/).pop();
    $('file').title = f.path;
    $('text').value = file.text;
    $('text').readOnly = Boolean(f.locked);
    $('files').hidden = !f.files.length;
    $('files').querySelector('ul').replaceChildren(...f.files.map((p) => make('li', {}, p)));
    $('editor').showModal();
    $('text').setSelectionRange(0, 0);
    $('text').focus();
    $('text').scrollTo(0, 0);
    edited();
  } catch (e) {
    tell(`The settings can't be opened: ${e.message}`);
  }
});

function verdict(text, kind) {
  const latestWord = text ?? (file.locked ? `${file.locked}. You can read it here.` : file.problem ? file.problem
    : file.checking ? 'Checking.' : dirty() ? 'No mistakes found. It counts after a restart.'
    : latest?.config_changed ? 'The file differs from what runs now. A restart makes it count.' : 'This is what runs now.');
  $('verdict').textContent = latestWord;
  $('verdict').className = kind ?? (file.problem || file.locked ? 'bad' : '');
  const wrong = Boolean(file.problem || file.checking || file.locked);
  $('save').disabled = file.busy || !dirty() || wrong;
  $('apply').disabled = file.busy || (dirty() && wrong);
  $('apply').textContent = dirty() ? 'Save and restart' : 'Restart';
}

const WORDS = /("(?:\\.|[^"\\])*"|'[^']*')|(#.*)|(^\s*\[.*?\]+)|([\w-]+)(?=\s*=)|\b(true|false|\d[\d_.]*)\b/g;

function edited() {
  file.sure = false;
  const lines = $('text').value.split('\n');
  const was = file.text.split('\n');
  // From the first line that differs to the last one.
  let top = 0;
  while (top < lines.length && lines[top] === was[top]) top++;
  let end = 0;
  while (end < lines.length - top && end < was.length - top && lines[lines.length - 1 - end] === was[was.length - 1 - end]) end++;
  $('lines').replaceChildren(...lines.map((_, i) => make('span', { className: i >= top && i < lines.length - end ? 'new' : '' }, `${i + 1}\n`)));
  const painted = [];
  for (const line of lines) {
    let from = 0;
    for (const m of line.matchAll(WORDS)) {
      painted.push(line.slice(from, m.index), make('span', { className: ['', 'str', 'com', 'sec', 'key', 'num'][m.slice(1).findIndex(Boolean) + 1] }, m[0]));
      from = m.index + m[0].length;
    }
    painted.push(`${line.slice(from)}\n`);
  }
  $('paint').replaceChildren(...painted);
  scrolled();
  clearTimeout(checker);
  file.checking = 0;
  file.problem = null;
  if (dirty()) {
    file.checking = ++checks;
    checker = setTimeout(check, 400, checks);
  }
  verdict();
}

async function check(mine) {
  let problem;
  try {
    ({ problem } = await send('POST', '/dashboard/config/check', { text: $('text').value }));
  } catch (e) {
    problem = `It can't be checked: ${e.message}`;
  }
  if (file.checking !== mine) return; // it was changed again
  file.checking = 0;
  file.problem = problem;
  verdict();
}

function scrolled() {
  const { scrollLeft, scrollTop } = $('text');
  $('paint').style.transform = `translate(${-scrollLeft}px, ${-scrollTop}px)`;
  $('lines').style.transform = `translateY(${-scrollTop}px)`;
}
$('text').addEventListener('input', edited);
$('text').addEventListener('scroll', scrolled);

async function save() {
  const text = $('text').value;
  const { revision } = await send('PUT', '/dashboard/config', { text, revision: file.revision });
  Object.assign(file, { text, revision });
  latest.config_changed = true;
}

async function during(work) {
  file.busy = true;
  verdict('One moment.');
  let wrong = null;
  try {
    await work();
  } catch (e) {
    wrong = e.message;
  }
  file.busy = false;
  if ($('editor').open) edited();
  if (wrong) verdict(`That didn't work: ${wrong}`, 'bad');
}

$('save').addEventListener('click', () => during(async () => {
  await save();
  ask();
}));
$('apply').addEventListener('click', () => during(async () => {
  if (dirty()) await save();
  const { port } = await send('POST', '/dashboard/restart');
  $('editor').close();
  restarting = !port;
  if (port) {
    const there = Object.assign(new URL(location.origin), { port });
    tell('Syrinx is moving to another port. Open it at ');
    $('notice').append(make('a', { href: there.href }, there.href));
  } else {
    tell('Syrinx is starting again.');
  }
}));

function close(e) {
  if (dirty() && !file.sure) {
    e.preventDefault();
    verdict("Your changes aren't saved. Close it again to drop them.", 'bad');
    file.sure = true;
    return;
  }
  clearTimeout(checker);
  $('editor').close();
}
$('close').addEventListener('click', close);
$('editor').addEventListener('cancel', close);

// ---------------------------------------------------------------- history

function history(always) {
  // A chart needs to know its size. It moves with the clock, but needn't be drawn again every time.
  const last = done.length ? done[done.length - 1].number : 0;
  if ($('page-console').hidden || $('tab-stats').hidden) return drawn = null;
  if (!always && drawn?.last === last && now - drawn.at < 30000) return;
  drawn = { last, at: now };
  $('tip').hidden = true;
  const range = Number($('range').value) * 1000;
  const only = $('model').value;
  const all = done.map((r) => ({ ...r, t: Date.parse(r.at) }));
  // Nothing is known from before counting began.
  const from = Math.min(now - 60000, Math.max(Date.parse(latest.counting_since), range ? now - range : Math.min(...all.map((r) => r.t))));
  const list = all.filter((r) => r.t >= from && (!only || r.model === only));
  const heard = list.filter((r) => r.listening_ms !== null);

  $('kept').textContent = `The last 500 requests are kept, also when Syrinx stops. There are ${done.length} now.`;
  const count = (end) => list.filter((r) => r.end === end).length;
  const tiles = [
    ['Requests', list.length.toLocaleString()],
    ['Median time to first sound', seconds(median(list.map((r) => r.first_sound_ms).filter((v) => v !== null)))],
    ['Median speed', times(median(list.map(speed).filter((v) => v !== null)))],
    ['Sound made', span(list.reduce((a, r) => a + r.sound_seconds, 0))],
    ...heard.length ? [['Median time to text', seconds(median(heard.map(answered).filter((v) => v !== null).map((v) => v * 1000)))], ['Listened to', span(heard.reduce((a, r) => a + r.heard_seconds, 0))]] : [],
    ['Failed', count('failed').toLocaleString()],
    ['Refused', count('refused').toLocaleString()],
  ];
  $('tiles').replaceChildren(...tiles.map(([k, v]) => make('div', { className: 'card' }, make('span', {}, k), make('b', {}, v))));

  const seen = new Set(list.map((r) => r.model));
  const shown = coloured.filter((m) => seen.delete(m)).map((m) => [m, colour(m)]);
  if (seen.size) shown.push([seen.size === 1 ? [...seen][0] ?? 'no model' : 'others', 's3']);
  $('legend').hidden = shown.length < 2;
  $('legend').replaceChildren(...shown.map(([m, c]) => make('span', {}, make('i', { className: c }), m)));

  scatter($('first'), list, from, (r) => r.first_sound_ms === null ? null : r.first_sound_ms / 1000,
    { log: true, write: (v) => `${v} s`, tell: (v) => seconds(v * 1000), label: 'Time to first sound of each request' });
  scatter($('speed'), list, from, speed, { write: (v) => `${v}×`, tell: times, mark: 1, markName: 'real time', label: 'Speed of each request' });
  for (const card of document.querySelectorAll('.listened')) card.hidden = !does(SIDES[1]);
  if (does(SIDES[1])) {
    scatter($('until-text'), list, from, answered,
      { log: true, write: (v) => `${v} s`, tell: (v) => seconds(v * 1000), label: 'Time to text of each recording' });
    scatter($('listening-speed'), list, from, hearing, { write: (v) => `${v}×`, tell: times, label: 'Listening speed of each recording' });
  }
  bars($('count'), list, from);

}

$('range').addEventListener('change', () => history(true));
$('model').addEventListener('change', () => history(true));
$('more').addEventListener('click', () => { rows += 100; table(); });
let width = innerWidth;
addEventListener('resize', () => {
  if (innerWidth === width || $('page').hidden) return;
  width = innerWidth;
  drawn = plotted = null;
  render();
});

// ---------------------------------------------------------------- charts

const EDGE = { left: 48, right: 12, top: 10, bottom: 24 };
const STEPS = [15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 10800, 21600, 43200, 86400, 604800].map((s) => s * 1000);

function tip(x, y, title, ...lines) {
  const t = $('tip');
  t.replaceChildren(make('b', {}, title), ...lines.map((l) => make('div', { className: 'quiet' }, l)));
  t.hidden = false;
  const box = t.getBoundingClientRect();
  t.style.left = `${Math.max(4, Math.min(x + 14, innerWidth - box.width - 8))}px`;
  t.style.top = `${y - box.height - 12 < 4 ? y + 16 : y - box.height - 12}px`;
}
const untip = () => { $('tip').hidden = true; };

function niceSteps(max, wanted) {
  const rough = max / wanted;
  const ten = 10 ** Math.floor(Math.log10(rough));
  const step = [1, 2, 5, 10].map((m) => m * ten).find((s) => s >= rough);
  const out = [];
  for (let i = 0; i * step < max + step; i++) out.push(Number((i * step).toPrecision(6)));
  return out;
}

// The part of a chart that is the same for all: where things go, the lines and the times.
function frame(box, from, ticks, y, write, label) {
  const w = Math.max(200, box.clientWidth);
  const h = box.clientHeight;
  const right = w - EDGE.right;
  const x = (t) => EDGE.left + (t - from) / (now - from) * (right - EDGE.left);
  const svg = draw('svg', { viewBox: `0 0 ${w} ${h}`, role: 'group', 'aria-label': label });
  ticks.forEach((v, i) => {
    svg.append(draw('line', { x1: EDGE.left, x2: right, y1: y(v), y2: y(v), class: i ? 'line' : 'base' }),
      draw('text', { x: EDGE.left - 8, y: y(v) + 4, 'text-anchor': 'end' }, write(v)));
  });
  const step = STEPS.find((s) => (now - from) / s <= Math.max(2, w / 130)) ?? (now - from) / 4;
  const zone = new Date(now).getTimezoneOffset() * 60000;
  for (let t = Math.ceil((from - zone) / step) * step + zone; t <= now; t += step) {
    if (x(t) < EDGE.left + 20 || x(t) > right - 20) continue;
    const d = new Date(t);
    const text = step >= 86400000 ? d.toLocaleDateString([], { month: 'short', day: 'numeric' })
      : d.toLocaleTimeString([], step < 60000 ? {} : { hour: '2-digit', minute: '2-digit' });
    svg.append(draw('text', { x: x(t), y: h - 5, 'text-anchor': 'middle' }, text));
  }
  return { svg, x, right };
}

const nothing = (box) => box.replaceChildren(make('div', { className: 'empty' }, 'Nothing in this time.'));

function scatter(box, list, from, value, { log, write, tell, mark, markName, label }) {
  const points = list.map((r) => ({ r, v: value(r) })).filter((p) => p.v !== null);
  if (!points.length) return nothing(box);
  const bottom = box.clientHeight - EDGE.bottom;
  const most = Math.max(...points.map((p) => p.v), mark ?? 0);
  let ticks, y;
  if (log) {
    const least = Math.max(0.01, Math.min(...points.map((p) => p.v)));
    const all = [-2, -1, 0, 1, 2, 3].flatMap((e) => [1, 2, 5].map((m) => Number((m * 10 ** e).toPrecision(1))));
    const low = all.filter((t) => t <= least).pop();
    const high = all.find((t) => t >= most && t > low) ?? most;
    ticks = all.filter((t) => t >= low && t <= high);
    if (ticks.length > 7) ticks = ticks.filter((t) => String(t).includes('1'));
    const bend = (v) => Math.log(Math.max(v, low) / low) / Math.log(high / low);
    y = (v) => bottom - bend(v) * (bottom - EDGE.top);
    // The first line is the bottom of the chart, whatever ticks are left.
    if (ticks[0] !== low) ticks.unshift(low);
    if (ticks[ticks.length - 1] !== high) ticks.push(high);
  } else {
    ticks = niceSteps(most, 4);
    y = (v) => bottom - v / ticks[ticks.length - 1] * (bottom - EDGE.top);
  }
  const { svg, x, right } = frame(box, from, ticks, y, write, label);
  if (mark !== undefined) {
    svg.append(draw('line', { x1: EDGE.left, x2: right, y1: y(mark), y2: y(mark), class: 'mark' }));
  }
  for (const p of points) {
    p.x = x(p.r.t);
    p.y = y(p.v);
    p.dot = draw('circle', { cx: p.x, cy: p.y, r: 5, class: `dot ${colour(p.r.model)}` });
    svg.append(p.dot);
  }
  if (mark !== undefined) svg.append(draw('text', { x: EDGE.left + 4, y: y(mark) + 15, class: 'over' }, markName));
  let on = null;
  const pick = (p) => {
    on?.dot.classList.remove('on');
    on = p;
    if (!p) return untip();
    p.dot.classList.add('on');
    const at = svg.getBoundingClientRect();
    tip(at.left + p.x, at.top + p.y, tell(p.v), [p.r.model, p.r.voice].filter(Boolean).join(', '),
      about(p.r)[1], ENDS[p.r.end][2]);
  };
  svg.addEventListener('pointermove', (e) => {
    const at = svg.getBoundingClientRect();
    const far = (p) => Math.hypot(p.x - (e.clientX - at.left), p.y - (e.clientY - at.top));
    const near = points.reduce((a, b) => far(b) < far(a) ? b : a);
    pick(far(near) < 40 ? near : null);
  });
  svg.addEventListener('pointerleave', () => pick(null));
  // With the keyboard: the arrows go from one request to the next.
  svg.setAttribute('tabindex', '0');
  svg.addEventListener('blur', () => pick(null));
  svg.addEventListener('keydown', (e) => {
    const step = { ArrowLeft: -1, ArrowRight: 1 }[e.key];
    if (!step) return;
    e.preventDefault();
    const i = on ? points.indexOf(on) + step : points.length - 1;
    pick(points[Math.max(0, Math.min(points.length - 1, i))]);
  });
  box.replaceChildren(svg);
}

function bars(box, list, from) {
  const step = STEPS.find((s) => (now - from) / s <= 48) ?? 604800000;
  $('bucket').textContent = `How many in each ${step < 60000 ? `${step / 1000} seconds` : step === 60000 ? 'minute'
    : step < 3600000 ? `${step / 60000} minutes` : step === 3600000 ? 'hour'
    : step < 86400000 ? `${step / 3600000} hours` : step === 86400000 ? 'day' : 'week'}`;
  if (!list.length) return nothing(box);
  const zone = new Date(now).getTimezoneOffset() * 60000;
  const slot = (t) => Math.floor((t - zone) / step) * step + zone;
  const groups = new Map();
  for (const r of list) {
    const g = groups.get(slot(r.t)) ?? groups.set(slot(r.t), new Map()).get(slot(r.t));
    const m = r.model ?? 'no model';
    g.set(m, (g.get(m) ?? 0) + 1);
  }
  const sum = (g) => [...g.values()].reduce((a, b) => a + b, 0);
  const ticks = niceSteps(Math.max(4, ...[...groups.values()].map(sum)), 4);
  const bottom = box.clientHeight - EDGE.bottom;
  const y = (v) => bottom - v / ticks[ticks.length - 1] * (bottom - EDGE.top);
  const { svg, x, right } = frame(box, from, ticks, y, String, 'Requests over time');
  for (const [t, g] of groups) {
    const left = Math.max(EDGE.left, x(t));
    const end = Math.min(right, x(t + step));
    // The newest is as wide as the others, though its time isn't over.
    const wide = Math.min(24, Math.max(2, x(t + step) - x(t) - 2));
    const at = Math.max(EDGE.left, Math.min((left + end) / 2 - wide / 2, right - wide));
    const names = [...models, 'no model'].filter((m) => g.has(m));
    const column = draw('g', { class: 'bars', tabindex: '0', role: 'img',
      'aria-label': `${clock(t)}: ${names.map((m) => `${m} ${g.get(m)}`).join(', ')}` });
    let below = 0;
    names.forEach((m, i) => {
      const top = y(below + g.get(m));
      const high = Math.max(1, y(below) - top - (i ? 2 : 0));
      const last = i === names.length - 1;
      const r = last ? Math.min(4, wide / 2, high) : 0;
      column.append(draw('path', { class: `bar ${colour(m)}`,
        d: `M${at},${top + high}V${top + r}Q${at},${top} ${at + r},${top}H${at + wide - r}Q${at + wide},${top} ${at + wide},${top + r}V${top + high}Z` }));
      below += g.get(m);
    });
    column.append(draw('rect', { class: 'hit', x: Math.min(left, at - 4), width: Math.max(end - left, wide + 8), y: EDGE.top, height: bottom - EDGE.top }));
    const say = () => {
      const b = svg.getBoundingClientRect();
      tip(b.left + at + wide, b.top + y(below), plural(below, 'request'), `${clock(t)} to ${clock(t + step)}`,
        ...names.map((m) => `${m}: ${g.get(m)}`));
    };
    column.addEventListener('pointerenter', say);
    column.addEventListener('focus', say);
    column.addEventListener('pointerleave', untip);
    column.addEventListener('blur', untip);
    svg.append(column);
  }
  box.replaceChildren(svg);
}

ask();
