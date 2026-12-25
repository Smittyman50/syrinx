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
let drawn = 0;
let admin = false;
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
const gb = (bytes) => bytes === null || bytes === undefined ? none
  : bytes < 1e8 ? `${(bytes / 1e6).toFixed(0)} MB` : `${(bytes / 1e9).toFixed(1)} GB`;
const seconds = (ms) => ms === null || ms === undefined ? none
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

// How fast sound was made, from the start of its turn. Too little sound says nothing.
const speed = (r) => r.speaking_ms > 0 && r.sound_seconds >= 0.1 ? r.sound_seconds * 1000 / r.speaking_ms : null;

function median(list) {
  if (!list.length) return null;
  const s = [...list].sort((a, b) => a - b);
  const m = s.length >> 1;
  return s.length % 2 ? s[m] : (s[m - 1] + s[m]) / 2;
}

const state = (icon, kind, text) => make('span', { className: `state ${kind}`, 'data-icon': icon }, text);
const ENDS = {
  done: ['✓', 'good', 'Done'],
  left: ['–', '', 'Listener left'],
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
      if (restarted) {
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
    $('offline').textContent = `The server can't be reached. This is how it was at ${clock(heard, true)}.`;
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
  $('models').replaceChildren();
  $('menu').replaceChildren();
  $('control').open = false;
  admin = false;
  forget();
  $('to-keys').hidden = true;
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

const PAGES = ['requests', 'models', 'keys'];

function turn() {
  let page = location.hash.slice(2);
  if (!PAGES.includes(page) || (page === 'keys' && !admin)) page = PAGES[0];
  for (const p of PAGES) $(`page-${p}`).hidden = p !== page;
  for (const a of document.querySelectorAll('nav a')) {
    if (a.hash === `#/${page}`) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
  $('tip').hidden = true;
  if ($('page').hidden) return;
  if (page === 'keys') listKeys();
  else forget(); // a new key isn't left lying around
  history();
}
addEventListener('hashchange', turn);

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
  $('about').textContent = `Syrinx ${data.version}, running for ${span((now - Date.parse(data.started)) / 1000)}`;

  const names = data.engines.map((e) => e.id);
  if (names.join() !== models.join()) {
    models = names;
    $('model').replaceChildren(make('option', { value: '' }, 'All models'),
      ...names.map((n) => make('option', { value: n }, n)));
  }
  if (admin !== data.admin) {
    admin = data.admin;
    $('to-keys').hidden = !admin;
    turn();
  }
  const kept = data.engines.map(model);
  if (kept.some((m, i) => $('models').children[i] !== m.cells)) {
    $('models').replaceChildren(...kept.map((m) => m.cells));
    $('menu').replaceChildren(...kept.map((m) => m.item));
  }
  control(data.engines);
  $('running').textContent = data.requests.active.length ? ` (${data.requests.active.length})` : '';
  $('machine').replaceChildren(...machine(data));
  $('now').replaceChildren(...busy(data));

  const fresh = data.requests.recent;
  done = done.concat(fresh).slice(-500);
  for (const r of fresh) {
    if (r.model && coloured.length < 3 && !coloured.includes(r.model)) coloured.push(r.model);
  }
  // The charts move with the clock, but needn't be drawn again every time.
  if (first) turn();
  else if (fresh.length || now - drawn > 30000) history();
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
    make('td', { className: 'n' }, on ? gb(e.memory) : none, on && e.gpu_memory ? more(`${gb(e.gpu_memory)} on the GPU`) : null),
    make('td', { className: 'n' }, s.voices === null ? none : String(s.voices)),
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

function meter(name, used, total, more) {
  const share = total ? used / total : 0;
  const fill = make('div');
  fill.style.width = `${(share * 100).toFixed(1)}%`;
  const bar = make('div', {
    className: `meter${share > 0.9 ? ' tight' : ''}`, role: 'meter', 'aria-label': name,
    'aria-valuemin': 0, 'aria-valuemax': 100, 'aria-valuenow': Math.round(share * 100),
  }, fill);
  return make('div', { className: 'card' }, make('h3', {}, name), bar, make('span', { className: 'quiet' }, more));
}

function machine(data) {
  const cards = [];
  const m = data.memory;
  if (m) cards.push(meter("The machine's memory", m.total - m.free, m.total, `${gb(m.free)} free of ${gb(m.total)}`));
  for (const g of data.gpus) {
    const work = g.busy_percent === null ? '' : `, ${g.busy_percent}% busy`;
    if (g.total) cards.push(meter(g.name, g.used ?? 0, g.total, `${gb(g.used)} used of ${gb(g.total)}${work}`));
  }
  return cards;
}

function busy(data) {
  const active = data.requests.active;
  if (!active.length) return [make('span', { className: 'quiet' }, 'Nothing is being spoken, and nothing is waiting.')];
  const row = (r) => {
    const doing = r.first_sound_ms !== null ? state('●', 'good', 'Speaking')
      : r.waited_ms !== null ? state('◌', 'busy', 'Starting to speak') : state('…', '', 'Waiting');
    const age = (now - Date.parse(r.at)) / 1000;
    const cells = [doing, r.key, r.voice ?? none, r.model ?? none];
    return make('tr', {}, ...cells.map((c) => make('td', {}, c)),
      make('td', { className: 'n' }, r.chars.toLocaleString()),
      make('td', { className: 'n' }, span(Math.max(0, age))),
      make('td', { className: 'n' }, r.sound_seconds ? span(r.sound_seconds) : none));
  };
  const head = ['Doing', 'Key', 'Voice', 'Model'].map((t) => make('th', {}, t))
    .concat(['Characters', 'Asked', 'Sound so far'].map((t) => make('th', { className: 'n' }, t)));
  return [make('div', { className: 'scroll' },
    make('table', {}, make('thead', {}, make('tr', {}, ...head)), make('tbody', {}, ...active.map(row))))];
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
$('copy').addEventListener('click', async () => {
  let copied = false;
  try {
    await navigator.clipboard.writeText($('secret').value);
    copied = true;
  } catch {
    // Browsers only offer the clipboard over HTTPS. This older way also works without.
    $('secret').select();
    copied = document.execCommand('copy');
  }
  $('copy').textContent = copied ? 'Copied' : 'Press Ctrl+C';
});

// ---------------------------------------------------------------- history

function history() {
  if ($('page-requests').hidden) return; // a chart needs to know its size
  drawn = now;
  $('tip').hidden = true;
  const range = Number($('range').value) * 1000;
  const only = $('model').value;
  const all = done.map((r) => ({ ...r, t: Date.parse(r.at) }));
  // Nothing is known from before the server started.
  const from = Math.min(now - 60000, Math.max(Date.parse(started), range ? now - range : Math.min(...all.map((r) => r.t))));
  const list = all.filter((r) => r.t >= from && (!only || r.model === only));

  $('kept').textContent = `The last 500 requests are kept until Syrinx restarts. There are ${done.length} now.`;
  const count = (end) => list.filter((r) => r.end === end).length;
  const tiles = [
    ['Requests', list.length.toLocaleString()],
    ['Median time to first sound', seconds(median(list.map((r) => r.first_sound_ms).filter((v) => v !== null)))],
    ['Median speed', times(median(list.map(speed).filter((v) => v !== null)))],
    ['Sound made', span(list.reduce((a, r) => a + r.sound_seconds, 0))],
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
    { log: true, write: (v) => `${v} s`, tell: (v) => seconds(v * 1000) });
  scatter($('speed'), list, from, speed, { write: (v) => `${v}×`, tell: times, mark: 1, markName: 'real time' });
  bars($('count'), list, from);

  const newest = list.slice().reverse();
  $('rows').replaceChildren(...newest.slice(0, rows).map((r) => make('tr', {},
    make('td', {}, clock(r.t, true)),
    make('td', {}, state(...ENDS[r.end]), r.problem ? make('span', { className: 'why' }, r.problem) : null),
    make('td', {}, r.key), make('td', {}, r.voice ?? none), make('td', {}, r.model ?? none),
    ...[r.chars.toLocaleString(), seconds(r.waited_ms), seconds(r.first_sound_ms),
      r.sound_seconds ? `${r.sound_seconds.toFixed(1)} s` : none, times(speed(r))]
      .map((v) => make('td', { className: 'n' }, v)))));
  if (!list.length) $('rows').append(make('tr', {}, make('td', { colSpan: 10, className: 'quiet' }, 'No requests in this time.')));
  $('more').hidden = newest.length <= rows;
}

$('range').addEventListener('change', history);
$('model').addEventListener('change', history);
$('more').addEventListener('click', () => { rows += 100; history(); });
let width = innerWidth;
addEventListener('resize', () => {
  if (innerWidth === width || $('page').hidden) return;
  width = innerWidth;
  history();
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

function scatter(box, list, from, value, { log, write, tell, mark, markName }) {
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
  const { svg, x, right } = frame(box, from, ticks, y, write, box.id === 'first' ? 'Time to first sound of each request' : 'Speed of each request');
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
      `${clock(p.r.t, true)}, ${plural(p.r.chars, 'character')}`, ENDS[p.r.end][2]);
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
