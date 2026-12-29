'use strict';
// No build step and no libraries. Text always goes in as text (never as HTML),
// because much of it was written by agents or came from the web.

const KEY = 'karta-session';
const page = document.getElementById('page'), spine = document.getElementById('spine'), toastBox = document.getElementById('toast');
let dirty = false, here = '', toastTimer;

function h(tag, props, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props || {})) {
    if (v === undefined || v === null || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'value' || k === 'checked' || k === 'disabled') e[k] = v;
    else e.setAttribute(k, v === true ? '' : v);
  }
  e.append(...kids.flat(9).filter((k) => k !== undefined && k !== null && k !== false));
  return e;
}

const icons = {
  overview: 'M12 3a9 9 0 1 0 9 9M12 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6M18.5 5.5h.01',
  agents: 'M9 11a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7M2.5 20c.5-4 3-6 6.5-6s6 2 6.5 6M16 4.5a3.5 3.5 0 0 1 0 6M18 14.5c2 .8 3.2 2.7 3.5 5.5',
  skills: 'M13 2 5 13.5h6L10 22l9-12h-6.5z',
  memory: 'M12 3 3 8l9 5 9-5zM3 12l9 5 9-5M3 16l9 5 9-5',
  mcp: 'M9 3v5M15 3v5M6 8h12v3a6 6 0 0 1-12 0zM12 17v4',
  sites: 'M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18M3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18',
  schedule: 'M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18M12 7v5l3.5 2',
  keys: 'M8 11a4.5 4.5 0 1 0 0 9 4.5 4.5 0 0 0 0-9M11.3 12.3 20 3.5M16 7.5l3 3',
  activity: 'M2.5 12H7l3-8 4 16 3-8h4.5',
  settings: 'M4 7h12M20 7h.01M4 17h.01M8 17h12M16 4.5v5M8 14.5v5',
  more: 'M4 7h16M4 12h16M4 17h16',
};
function icon(name) {
  const ns = 'http://www.w3.org/2000/svg', svg = document.createElementNS(ns, 'svg'), path = document.createElementNS(ns, 'path');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  path.setAttribute('d', icons[name]);
  svg.append(path);
  return svg;
}

function toast(text, bad) {
  toastBox.textContent = text;
  toastBox.className = 'show' + (bad ? ' bad' : '');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => (toastBox.className = ''), bad ? 8000 : 3000);
}

async function api(method, path, body) {
  const r = await fetch('/console/api' + path, {
    method,
    headers: { 'x-karta-session': localStorage.getItem(KEY) || '', ...(body && { 'content-type': 'application/json' }) },
    body: body && JSON.stringify(body),
  }).catch(() => { throw new Error('Karta did not answer. Check that you are on your tailnet.'); });
  if (r.status === 401) { localStorage.removeItem(KEY); gate(); throw new Error('Sign in again.'); }
  const v = await r.json().catch(() => ({ error: `Something went wrong (${r.status}).` }));
  if (!r.ok) throw new Error(v.error || `Something went wrong (${r.status}).`);
  return v;
}

/** A button that runs `work` once at a time and shows what happened. */
function action(label, work, { kind = '', ok, sure } = {}) {
  const b = h('button', { type: 'button', class: kind, onclick: async () => {
    if (sure && !confirm(sure)) return;
    b.disabled = true;
    try { await work(); if (ok) toast(ok); } catch (e) { toast(e.message, true); } finally { b.disabled = false; }
  } }, label);
  return b;
}
const go = (to) => { dirty = false; if (location.hash === to) render(); else location.hash = to; };
const field = (label, input, hint) => h('label', null, h('span', null, label), input, hint && h('small', null, hint));
const heading = (title, ...right) => h('div', { class: 'top' }, h('h1', null, title), right);
const option = (value, text, now) => { const o = h('option', { value }, text); o.selected = value === now; return o; };
const list = (items, empty) => items.length ? h('ul', { class: 'list' }, items.map((i) => h('li', null, i))) : h('p', { class: 'faint' }, empty);
const seg = encodeURIComponent;
const modelName = (roles, m) => (roles[m] ? `${m} (${roles[m]})` : m);

/** Checkboxes for a set of names, with an optional "all" switch. */
function pick(legend, names, chosen, { all, hint } = {}) {
  const on = new Set(chosen), everything = all && (chosen.length === 0 || on.has('*'));
  const boxes = names.map((n) => h('input', { type: 'checkbox', value: n, checked: everything || on.has(n) }));
  const grid = h('div', { class: 'checks', hidden: everything }, names.map((n, i) => h('label', null, boxes[i], n)));
  const sw = all && h('input', { type: 'checkbox', checked: everything, onchange: () => (grid.hidden = sw.checked) });
  const el = h('fieldset', null, h('legend', null, legend), sw && h('label', { class: 'check' }, sw, all), grid, hint && h('small', null, hint));
  return { el, get: () => (sw && sw.checked ? null : boxes.filter((b) => b.checked).map((b) => b.value)) };
}

/** A search box whose results appear below it. */
function finder(placeholder, search, show) {
  const q = h('input', { type: 'search', placeholder, 'aria-label': placeholder }), box = h('div');
  const run = async () => {
    box.replaceChildren(h('p', { class: 'faint' }, 'Searching…'));
    try { box.replaceChildren(list((await search(q.value)).map(show), 'Nothing found. Try other words.')); } catch (e) { box.replaceChildren(h('p', { class: 'bad' }, e.message)); }
    dirty = false;
  };
  return h('div', null, h('form', { class: 'row', onsubmit: (e) => { e.preventDefault(); run(); } }, q, h('button', { type: 'submit' }, 'Search')), box);
}
/** A server chosen in the registry, on its way to the "Add a server" form. */
let chosen = null;

// ---- pages ----------------------------------------------------------------

const pages = {
  async overview() {
    const o = await api('GET', '/overview');
    const health = h('div', null, h('p', { class: 'faint' }, 'Checking…'));
    api('GET', '/health').then((checks) => {
      const bad = checks.filter((c) => c.level !== 'ok');
      health.replaceChildren(
        h('p', { class: bad.length ? '' : 'good' }, bad.length ? `${bad.length} of ${checks.length} checks need a look.` : `All ${checks.length} checks passed.`),
        bad.length ? list(bad.map((c) => h('div', null, h('strong', { class: c.level === 'fail' ? 'bad' : 'warn' }, c.level === 'fail' ? 'Broken' : 'Could be better'), c.what, c.fix && h('small', null, c.fix)))) : '');
    }).catch((e) => health.replaceChildren(h('p', { class: 'bad' }, e.message)));
    return [
      h('h1', null, 'Overview'),
      h('h2', null, 'Agents'),
      list(o.agents.map((a) => h('a', { href: `#/agents/${seg(a.name)}` }, h('strong', null, a.name), a.role,
        h('small', null, a.lead ? 'Lead, ' : '', a.running ? h('span', { class: 'good' }, 'running') : h('span', { class: 'warn' }, 'no bot, works through the lead'))))),
      h('h2', null, 'Model plan'), h('p', null, o.quota || 'Usage is not available right now.'),
      h('h2', null, 'Next scheduled task'),
      h('p', null, o.next_task ? `${o.next_task.next}, ${o.next_task.agent}: ${o.next_task.prompt}` : 'Nothing is scheduled.'),
      h('h2', null, 'Running previews'),
      list(o.previews.map((p) => h('a', { href: /^https?:/.test(p.url) ? p.url : '#/', target: '_blank', rel: 'noreferrer' }, h('strong', null, p.title), p.url)), 'No previews are running.'),
      h('h2', null, 'Health'), health,
      h('div', { class: 'row' },
        action('Restart Karta', restart, { sure: 'Restart now? Tasks in progress are stopped.' }),
        action('Sign out everywhere', async () => { await api('POST', '/sign-out'); localStorage.removeItem(KEY); gate(); }, { kind: 'plain' })),
      h('p', { class: 'faint' }, `Karta ${o.version}. Signed in as ${o.login}.`),
    ];
  },

  async agents(name) {
    const d = await api('GET', '/agents');
    if (!name) {
      const n = h('input', { placeholder: 'scout', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' }), role = h('input', { placeholder: 'Researches products and prices' });
      return [
        h('h1', null, 'Agents'),
        list(d.agents.map((a) => h('a', { href: `#/agents/${seg(a.file.name)}` }, h('strong', null, a.file.name), a.file.role,
          h('small', null, `${a.file.lead ? 'Lead. ' : ''}Model: ${modelName(d.model_roles, a.file.model)}`)))),
        h('h2', null, 'Add an agent'), field('Name', n, 'Lowercase, for example “scout”.'), field('Role', role),
        action('Add agent', async () => { const v = n.value.trim(); await api('POST', '/agents', { name: v, role: role.value }); go(`#/agents/${seg(v)}`); }, { kind: 'main', ok: 'Agent added' }),
      ];
    }
    const a = d.agents.find((x) => x.file.name === name);
    if (!a) return missing('agent', '#/agents');
    const f = a.file;
    const role = h('input', { value: f.role }), steps = h('input', { type: 'number', inputmode: 'numeric', min: 1, max: 200, value: f.max_steps });
    const lead = h('input', { type: 'checkbox', checked: f.lead, disabled: f.lead });
    const roles = Object.keys(d.model_roles).filter((r) => r !== 'embedding');
    const model = h('select', null, roles.map((r) => option(r, modelName(d.model_roles, r), f.model)), !roles.includes(f.model) && option(f.model, f.model, f.model));
    const soul = h('textarea', { value: a.soul }), beat = h('textarea', { class: 'short', value: a.heartbeat });
    const tools = pick('More tools', d.tools, f.tools.length ? f.tools : ['none'], { all: 'All tools, including ones added later', hint: 'Memory, skills, reminders, previews and asking for keys are always available.' });
    const basic = h('input', { type: 'checkbox', checked: f.basic_tools });
    const skills = pick('Skills', d.skills, f.skills, { all: 'All skills' });
    const mates = d.agents.map((x) => x.file.name).filter((x) => x !== name);
    const team = pick('Can hand work to', mates, f.delegates_to);
    const token = h('input', { type: 'password', autocomplete: 'off' });
    return [
      back('#/agents', 'All agents'), h('h1', null, name),
      field('Role', role),
      field('Character and rules', soul, 'SOUL.md. Applies from the next message. The agent can also add to it at night.'),
      field('Model', model), h('label', { class: 'check' }, lead, 'Lead: speaks for the team'),
      h('label', { class: 'check' }, basic, 'Basic tools: web search, files, command line, and finding skills and MCP servers'),
      tools.el, skills.el, mates.length > 0 && team.el,
      field('Steps per message', steps, 'How many model calls one message may use.'),
      field('Regular checklist', beat, `HEARTBEAT.md. ${d.heartbeat_minutes ? `Checked every ${d.heartbeat_minutes} minutes.` : 'Off: set the interval in Settings to use it.'}`),
      h('div', { class: 'row save' },
        action('Save changes', async () => {
          const t = tools.get(), s = skills.get();
          if (s && !s.length) throw new Error('Choose at least one skill, or allow all of them.');
          await api('PUT', `/agents/${seg(name)}`, {
            file: { ...f, role: role.value, lead: lead.checked, model: model.value, tools: t || ['*'], basic_tools: basic.checked, skills: s || [], delegates_to: team.get(), max_steps: Number(steps.value) },
            soul: soul.value, heartbeat: beat.value, was_soul: a.soul, was_heartbeat: a.heartbeat,
          });
          go(`#/agents/${seg(name)}`);
        }, { kind: 'main', ok: 'Changes saved' })),
        h('div', { class: 'row' }, !f.lead && action('Remove agent', async () => { await api('DELETE', `/agents/${seg(name)}`); go('#/agents'); },
          { kind: 'risky', ok: 'Agent removed', sure: `Remove ${name}? Its scheduled tasks are cancelled. Its files are kept in retired-agents.` })),
      h('h2', null, 'Telegram bot'),
      h('p', null, a.has_bot ? 'A bot token is saved.' : 'No bot yet, so it works through the lead. Send /team to your lead on Telegram to create one with a tap, or paste a token from @BotFather here. If BotFather asks you to wait, try again tomorrow.'),
      field(a.has_bot ? 'Replace the token' : 'Token', token),
      action('Save token', async () => {
        if (!token.value.trim()) throw new Error('Paste the token first.');
        await api('PUT', '/keys', { name: (f.telegram_bot || `secret://telegram/${name}`).replace('secret://', ''), value: token.value, scopes: ['telegram'] });
        go(`#/agents/${seg(name)}`);
      }, { ok: 'Token saved. Restart Karta to use it.' }),
    ];
  },

  async skills(name, file) {
    const all = await api('GET', '/skills');
    if (!name) return [
      heading('Skills', h('a', { class: 'button', href: '#/skills/+' }, 'New skill')),
      h('p', { class: 'faint' }, 'Instructions agents open when a task needs them. They write their own too, after you approve each one.'),
      list(all.map((s) => h('a', { href: `#/skills/${seg(s.name)}` }, h('strong', null, s.name), s.builtin && h('span', { class: 'faint' }, 'built in'), h('small', null, s.description)))),
      h('h2', null, 'Find more skills'),
      h('p', { class: 'faint' }, 'Other people wrote these. Agents follow them, so read one before you install it.'),
      finder('For example: seo audit', (q) => api('GET', `/find/skills?q=${seg(q)}`), (s) => h('div', { class: 'split' },
        h('div', null, h('strong', null, s.name), h('small', null, h('a', { href: s.link, target: '_blank', rel: 'noreferrer' }, s.id.split('/').slice(0, 2).join('/')), `, installed ${s.installs.toLocaleString()} times`)),
        action('Install', async () => { const r = await api('POST', '/find/skills', { id: s.id }); go(`#/skills/${seg(r.name)}`); }, { ok: 'Skill installed', sure: `Install ${s.name}? Your agents will follow its instructions.` }))),
    ];
    const fresh = name === '+', s = fresh ? { name: '', description: '', body: '', files: [] } : all.find((x) => x.name === name);
    if (!s) return missing('skill', '#/skills');
    const base = `/skills/${seg(name)}`;
    if (file) {
      const isNew = file === '+', path = h('input', { value: isNew ? '' : file, disabled: !isNew, placeholder: 'scripts/report.py' });
      const was = isNew ? '' : (await api('GET', `${base}/file?path=${seg(file)}`)).text, text = h('textarea', { value: was });
      return [back(`#${base}`, name), h('h1', null, isNew ? 'New file' : file), isNew && field('File name', path), field('Contents', text),
        h('div', { class: 'row save' },
          action('Save file', async () => { await api('PUT', `${base}/file`, { path: path.value.trim(), text: text.value, was }); go(`#${base}`); }, { kind: 'main', ok: 'File saved' })),
        h('div', { class: 'row' }, !isNew && action('Delete file', async () => { await api('DELETE', `${base}/file?path=${seg(file)}`); go(`#${base}`); }, { kind: 'risky', ok: 'File deleted', sure: `Delete ${file}? This can't be undone.` }))];
    }
    const id = h('input', { value: s.name, disabled: !fresh, autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false', placeholder: 'weekly-report' });
    const about = h('textarea', { class: 'short', value: s.description }), body = h('textarea', { value: s.body });
    return [
      back('#/skills', 'All skills'), h('h1', null, fresh ? 'New skill' : name),
      s.builtin && h('p', { class: 'faint' }, 'This one is built in. Saving creates your own version, which replaces it.'),
      fresh && field('Name', id, 'Lowercase letters, digits and dashes.'),
      field('What it does and when to use it', about, 'Agents only see this line until they open the skill.'), field('Instructions', body),
      h('div', { class: 'row save' },
        action(fresh ? 'Create skill' : 'Save changes', async () => {
          const to = fresh ? id.value.trim() : name;
          await api('PUT', `/skills/${seg(to)}`, { description: about.value, body: body.value, was: fresh ? null : s.body });
          go(`#/skills/${seg(to)}`);
        }, { kind: 'main', ok: fresh ? 'Skill created' : 'Changes saved' })),
        h('div', { class: 'row' }, !fresh && !s.builtin && action('Remove skill', async () => { await api('DELETE', base); go('#/skills'); }, { kind: 'risky', ok: 'Skill removed', sure: `Remove ${name}? Its folder is kept in skills/.removed.` })),
      !fresh && !s.builtin && [h('h2', null, 'Files'), list(s.files.map((p) => h('a', { href: `#${base}/${seg(p)}` }, h('strong', null, p))), 'Scripts and documents this skill uses go here.'),
        h('a', { class: 'button', href: `#${base}/+` }, 'Add file')],
    ];
  },

  async mcp(name) {
    const all = await api('GET', '/mcp');
    if (!name) return [
      heading('MCP servers', h('a', { class: 'button', href: '#/mcp/+' }, 'Add server')),
      h('p', { class: 'faint' }, 'Outside services agents can use, like GitHub or a calendar.'),
      list(Object.entries(all).map(([n, c]) => h('a', { href: `#/mcp/${seg(n)}` }, h('strong', null, n), h('small', null, c.url || [c.command, ...(c.args || [])].join(' ')))), 'No servers yet. Add one with its address, or a command to run on the machine.'),
      h('h2', null, 'Find a server'),
      h('p', { class: 'faint' }, 'From the public MCP registry. Prefer the one the service publishes itself.'),
      finder('For example: notion', (q) => api('GET', `/find/mcp?q=${seg(q)}`), (o) => h('div', { class: 'split' },
        h('div', null, h('strong', null, o.name), o.description, h('small', null, o.config ? [o.needs.length ? `Needs: ${o.needs.map(([k, w]) => w || k).join('; ')}. ` : '', o.note] : `Can’t be used: ${o.note}.`)),
        o.config && h('button', { type: 'button', onclick: () => { chosen = o; go('#/mcp/+'); } }, 'Choose'))),
    ];
    const fresh = name === '+', from = fresh && chosen, c = from ? from.config : fresh ? { url: '', approve: 'writes' } : all[name];
    chosen = null;
    if (!c) return missing('server', '#/mcp');
    const id = h('input', { value: from ? from.id : '', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false', placeholder: 'github' });
    const url = h('input', { type: 'url', value: c.url || '', placeholder: 'https://example.com/mcp' }), auth = h('input', { value: c.auth || '', placeholder: 'secret://github', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' });
    const cmd = h('input', { value: c.command || '', placeholder: 'npx' }), args = h('textarea', { class: 'short', value: (c.args || []).join('\n') });
    const env = h('textarea', { class: 'short', value: Object.entries(c.env || {}).map(([k, v]) => `${k}=${v}`).join('\n') });
    const remote = h('div', null, field('Address', url), field('Key', auth, 'Optional. Save the key under Keys first, and allow it for this server’s name.'));
    const local = h('div', null, field('Command', cmd), field('Arguments', args, 'One per line.'), field('Environment', env, 'One NAME=value per line. Use secret://name for keys. Runs in the sandbox.'));
    const kind = h('select', { onchange: () => show() }, option('remote', 'A web address', c.command ? 'local' : 'remote'), option('local', 'A command on this machine', c.command ? 'local' : 'remote'));
    const show = () => { remote.hidden = kind.value !== 'remote'; local.hidden = kind.value !== 'local'; };
    show();
    const ask = h('select', null, option('writes', 'Ask before calls that change something', c.approve), option('always', 'Ask before every call', c.approve), option('never', 'Never ask', c.approve));
    const tools = h('div');
    const lines = (t) => t.value.split('\n').map((l) => l.trim()).filter(Boolean);
    return [
      back('#/mcp', 'All servers'), h('h1', null, fresh ? 'Add a server' : name),
      from && from.needs.length > 0 && [h('p', null, 'Before it can connect, save these under Keys, and allow each for this server’s name:'), list(from.needs.map(([k, w]) => h('div', null, h('strong', null, k), h('small', null, w))))],
      fresh && field('Name', id, 'Letters, digits and _.'), field('Type', kind), remote, local, field('Approval', ask),
      h('div', { class: 'row save' },
        action(fresh ? 'Add server' : 'Save changes', async () => {
          const to = fresh ? id.value.trim() : name, v = { approve: ask.value };
          if (fresh && all[to]) throw new Error('There is already a server with this name.');
          if (kind.value === 'remote') { v.url = url.value.trim(); if (auth.value.trim()) v.auth = auth.value.trim(); } else {
            v.command = cmd.value.trim(); v.args = lines(args);
            v.env = Object.fromEntries(lines(env).map((l) => { const i = l.indexOf('='); if (i < 1) throw new Error(`“${l}” is not NAME=value.`); return [l.slice(0, i), l.slice(i + 1)]; }));
          }
          await api('PUT', `/mcp/${seg(to)}`, v); go(`#/mcp/${seg(to)}`);
        }, { kind: 'main', ok: fresh ? 'Server added' : 'Changes saved' }),
        !fresh && action('Test connection', async () => {
          tools.replaceChildren(h('p', { class: 'faint' }, 'Connecting…'));
          try {
            const t = await api('GET', `/mcp/${seg(name)}/tools`);
            tools.replaceChildren(h('h2', null, `Connected: ${t.length} tools`), list(t.map((x) => h('div', null, h('strong', null, x.name), x.read_only && h('span', { class: 'faint' }, 'read only'), h('small', null, x.description))), 'It offers no tools.'));
          } catch (e) { tools.replaceChildren(h('p', { class: 'bad' }, e.message)); }
        })),
        h('div', { class: 'row' }, !fresh && action('Remove server', async () => { await api('DELETE', `/mcp/${seg(name)}`); go('#/mcp'); }, { kind: 'risky', ok: 'Server removed', sure: `Remove ${name}?` })),
      tools,
    ];
  },

  async memory() {
    const [{ text }, { agents }] = await Promise.all([api('GET', '/profile'), api('GET', '/agents')]);
    const about = h('textarea', { value: text }), box = h('div'), rules = h('div'), room = h('p', { class: 'faint' }), q = h('input', { type: 'search', placeholder: 'Search memories', 'aria-label': 'Search memories' });
    const levels = [[1, 'Trivial'], [2, 'Minor'], [3, 'Normal'], [4, 'Important'], [5, 'Essential']];
    const level = (now) => h('select', { 'aria-label': 'Importance' }, levels.map(([v, t]) => option(v, t, Math.round(now))));
    const source = (f) => {
      if (f.source === 'outside') return h('small', { class: 'bad' }, `From outside text${f.origin ? ` (${f.origin})` : ''}. You haven’t confirmed it.`);
      if (f.quote) return h('small', null, `You said: “${f.quote}”`);
      return f.source === 'unknown' && h('small', null, 'Saved before Karta noted where memories come from.');
    };
    const load = async () => {
      const r = await api('GET', `/memory?q=${seg(q.value)}`);
      const day = (t) => new Date(t * 1000).toLocaleDateString();
      const row = (f) => {
        const el = h('div', { class: 'split' }), who = f.agent || 'Everyone', when = `${day(f.said)}${f.until ? ` until ${day(f.until)}` : ''}`;
        const old = f.before.map((b) => h('small', null, `${b.until ? `Until ${day(b.until)}` : 'An earlier version'}: ${b.text}`));
        const read = () => el.replaceChildren(h('div', null, f.text, h('small', null, `${who}, ${when}${f.rule ? '' : `, used ${f.uses} times`}`), source(f), old), h('button', { type: 'button', class: 'plain', onclick: edit }, 'Edit'));
        const edit = () => {
          const t = h('textarea', { class: 'short', value: f.text, 'aria-label': 'Memory' }), l = level(f.importance);
          const save = (label, share, kind, rule) => action(label, async () => { await api('PUT', `/memory/${f.id}`, { text: t.value, importance: Number(l.value), share, rule }); dirty = false; await load(); }, { kind, ok: 'Memory saved' });
          el.replaceChildren(h('div', null, t, f.source === 'outside' && h('small', null, 'Saving confirms that this is true.'), h('div', { class: 'row' }, l,
            save('Save', false, 'main'), f.agent && save('Save and share with everyone', true, 'plain'), save(f.rule ? 'Make it an ordinary memory' : 'Make it a rule', false, 'plain', !f.rule),
            h('button', { type: 'button', class: 'risky', onclick: forget }, 'Forget'),
            h('button', { type: 'button', class: 'plain', onclick: read }, 'Cancel'))));
          t.focus();
        };
        const forget = () => {
          const words = h('input', { type: 'text', 'aria-label': 'Words' }), found = h('div');
          const named = () => words.value.split(',').map((w) => w.trim()).filter(Boolean);
          let shown, asked = 0;
          const look = async () => {
            const now = ++asked, w = named();
            shown = null; all.disabled = true;
            const r = await api('POST', `/memory/${f.id}/traces`, { words: w });
            if (now !== asked) return;
            shown = { words: w, facts: r.facts, messages: r.messages, mark: r.mark }; all.disabled = !w.length;
            found.replaceChildren(list(r.items, ''));
          };
          const all = action('Remove all of this', async () => {
            const r = await api('POST', `/memory/${f.id}/forget`, shown);
            dirty = false;
            const left = [r.files.length && `Still mentioned in: ${r.files.slice(0, 10).join(', ')}.`, !r.all && 'Not all files were looked at.', !r.cleaned && 'Its files still have traces, as they are in use or the disk is full. Karta tries again every few minutes.'].filter(Boolean).join(' ');
            toast(left ? `Forgotten. ${left}` : 'Forgotten', Boolean(left));
            await load();
          }, { kind: 'risky', sure: 'Remove everything on this list for good?' });
          let soon;
          words.addEventListener('input', () => { shown = null; all.disabled = true; clearTimeout(soon); soon = setTimeout(() => look().catch((x) => toast(x.message, true)), 400); });
          el.replaceChildren(h('div', null, field('Which words give it away?', words, 'Rare words, like a name or a code, separated by commas. Every message with one of them goes.'), found,
            h('small', null, 'Whole messages go, with everything in them. Telegram keeps its own copy; delete it there.'), h('div', { class: 'row' }, all,
            action('Only this memory', async () => { await api('DELETE', `/memory/${f.id}?agent=${seg(f.agent)}`); dirty = false; await load(); }, { kind: 'plain', ok: 'Memory deleted', sure: 'Delete this memory? What was said in chats stays.' }),
            h('button', { type: 'button', class: 'plain', onclick: read }, 'Cancel'))));
          look().catch((x) => toast(x.message, true));
          words.focus();
        };
        read();
        return el;
      };
      const [on, off] = [r.facts.filter((f) => f.rule), r.facts.filter((f) => !f.rule)];
      rules.replaceChildren(list(on.map(row), q.value ? 'No rule matches.' : 'No rules yet. Tell an agent how you want something done from now on, or add one below.'));
      const full = r.rules.used > r.rules.max;
      room.className = full ? 'bad' : 'faint';
      room.textContent = `${r.rules.used.toLocaleString()} of ${r.rules.max.toLocaleString()} characters used.${full ? ' Agents don’t see all of them with each message. Merge or remove some.' : ''}`;
      box.replaceChildren(list(off.map(row), q.value ? 'Nothing matches.' : 'Nothing remembered yet. Agents add to this as you talk to them.'), r.more ? h('p', { class: 'faint' }, 'Only the newest 300 are shown. Search to find older ones.') : '');
    };
    let wait;
    q.addEventListener('input', (e) => { e.stopPropagation(); clearTimeout(wait); wait = setTimeout(() => load().catch((x) => toast(x.message, true)), 250); });
    await load();
    const fact = h('textarea', { class: 'short' }), kind = h('select', null, option('', 'A memory', ''), option('rule', 'A rule for every message', '')), who = h('select', null, option('', 'Everyone', ''), agents.map((a) => option(a.file.name, a.file.name, ''))), imp = level(3);
    return [
      h('h1', null, 'Memory'),
      field('About you', about, 'USER.md. Every agent reads this with each message.'),
      action('Save changes', async () => { await api('PUT', '/profile', { text: about.value, was: text }); go('#/memory'); }, { kind: 'main', ok: 'Changes saved' }),
      h('div', { class: 'row' }, q),
      h('h2', null, 'Your rules'), h('p', null, 'Agents see these with every message and follow them in everything they do.'), rules, room,
      h('h2', null, 'What they remember'), box,
      h('h2', null, 'Add a memory'), field('What to remember', fact), field('Save as', kind), field('For', who), field('Importance', imp),
      action('Add memory', async () => { await api('POST', '/memory', { text: fact.value, agent: who.value, importance: Number(imp.value), rule: kind.value === 'rule' }); go('#/memory'); }, { ok: 'Memory added' }),
    ];
  },

  async schedule() {
    const [tasks, { agents }] = await Promise.all([api('GET', '/schedule'), api('GET', '/agents')]);
    const who = h('select', null, agents.map((a) => option(a.file.name, a.file.name, ''))), what = h('textarea', { class: 'short' });
    const at = h('input', { type: 'datetime-local' }), cron = h('input', { placeholder: '0 9 * * 1-5' });
    const once = field('Time', at, 'In the machine’s time zone.'), often = field('Repeat', cron, 'Minute, hour, day of month, month, day of week. “0 9 * * 1-5” is 9:00 on weekdays.');
    const how = h('select', { onchange: () => { once.hidden = how.value !== 'once'; often.hidden = how.value === 'once'; } }, option('once', 'Once', 'once'), option('often', 'Repeatedly', 'once'));
    often.hidden = true;
    return [
      h('h1', null, 'Schedule'),
      list(tasks.map((t) => h('div', { class: 'split' }, h('div', null, h('strong', null, t.next), t.prompt, h('small', null, `${t.agent}${t.cron ? `, repeats: ${t.cron}` : ', once'}${t.outside ? `, set up after reading outside text (${t.outside})` : ''}`)),
        action('Cancel task', async () => { await api('DELETE', `/schedule/${seg(t.agent)}/${seg(t.id)}`); go('#/schedule'); }, { kind: 'plain', ok: 'Task cancelled', sure: 'Cancel this task?' }))), 'Nothing is scheduled.'),
      h('h2', null, 'Add a task'), field('Agent', who), field('What to do', what, 'The result comes to you on Telegram.'), field('When', how), once, often,
      action('Add task', async () => { await api('POST', '/schedule', { agent: who.value, prompt: what.value, ...(how.value === 'once' ? { at: at.value } : { cron: cron.value }) }); go('#/schedule'); }, { kind: 'main', ok: 'Task added' }),
    ];
  },

  async keys(name) {
    const all = await api('GET', '/keys');
    const k = all.find((x) => x.name === name);
    if (name && !k) return missing('key', '#/keys');
    const id = h('input', { autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false', placeholder: 'github' }), value = h('input', { type: 'password', autocomplete: 'off' });
    const scopes = h('input', { value: k ? k.scopes.join(', ') : '', placeholder: 'shell, github', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' });
    const save = (label, ok) => action(label, async () => {
      const n = k ? name : id.value.trim();
      if (!k && all.some((x) => x.name === n)) throw new Error('There is already a key with this name. Open it to replace it.');
      if (!k && !value.value.trim()) throw new Error('Paste the key first.');
      await api('PUT', '/keys', { name: n, value: value.value, scopes: scopes.value.split(',') }); go('#/keys');
    }, { kind: 'main', ok });
    const form = [field('Allowed for', scopes, 'Tools or MCP servers, separated by commas. For example shell, browser or github. Use * for all.')];
    if (k) return [
      back('#/keys', 'All keys'), h('h1', null, name), h('p', { class: 'faint' }, `Agents use it as secret://${name}. Its value can’t be shown.`),
      field('New value', value, 'Leave empty to keep the saved one.'), form,
      h('div', { class: 'row save' }, save('Save changes', 'Changes saved')),
        h('div', { class: 'row' }, action('Delete key', async () => { await api('POST', '/keys/remove', { name }); go('#/keys'); }, { kind: 'risky', ok: 'Key deleted', sure: `Delete ${name}? Whatever uses it stops working.` })),
    ];
    return [
      h('h1', null, 'Keys'), h('p', { class: 'faint' }, 'Stored encrypted. Agents use a key by name and never see it.'),
      list(all.map((x) => h('a', { href: `#/keys/${seg(x.name)}` }, h('strong', null, x.name), h('small', null, `Allowed for ${x.scopes.join(', ')}. ${x.used ? `Last used ${new Date(x.used).toLocaleString()}` : 'Never used'}`))), 'No keys saved.'),
      h('h2', null, 'Add a key'), field('Name', id), field('Value', value), form, save('Add key', 'Key added'),
    ];
  },

  async sites() {
    const s = await api('GET', '/sites');
    const site = h('input', { placeholder: 'example.com', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' });
    const device = h('input', { placeholder: '192.168.1.20:8123', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' });
    const send = (path, body) => async () => { await api('POST', path, body()); dirty = false; await render(); };
    const remove = (body, sure) => action('Remove', send('/sites/remove', () => body), { kind: 'plain', ok: 'Removed', sure });
    return [
      h('h1', null, 'Sites'),
      s.open && h('div', { class: 'notice' }, h('p', null, 'Agents’ commands can contact any site, because config.toml has commands = "open". The list below only covers reading the web and the browser.')),
      h('p', null, 'Your agents contact these without asking. A site you approve can receive anything an agent sends it. npm’s registry also works without asking, so that packages install.'),
      list(s.approved.map((a) => h('div', { class: 'split' }, h('div', null, h('strong', null, a.site),
        h('small', null, `${a.server ? `Only for the MCP server ${a.server}` : 'For all agents'}${a.by ? `. ${a.by === 'you' ? 'Added by you' : `Asked by ${a.by}`}` : ''}${a.on ? `, ${a.on}` : ''}`)),
        remove({ site: a.site, server: a.server }, `Remove ${a.site}? Agents ask again before they contact it.`))), 'No sites yet. Press “Always allow” when an agent asks, or add one here.'),
      field('Approve a site', site, 'This exact name. www.example.com is a different site.'),
      action('Approve site', send('/sites', () => ({ site: site.value })), { kind: 'main', ok: 'Site approved' }),
      h('h2', null, 'Devices at home'),
      h('p', null, 'Agents can’t reach your home network, your tailnet or this machine, and can’t ask to. List a device here to let them.'),
      list(s.local.map((l) => h('div', { class: 'split' }, h('strong', null, l), remove({ site: l, local: true }, `Remove ${l}?`))), 'None.'),
      field('Allow a device', device, 'Address and port. Without a port, every port on it.'),
      action('Allow device', send('/sites', () => ({ site: device.value, local: true })), { ok: 'Device allowed', sure: 'Let every agent use this device without asking?' }),
      h('h2', null, 'Recently blocked'),
      list(s.blocked.map((b) => h('div', null, h('strong', null, b.site), h('small', null, `${b.agent}, ${new Date(b.ts).toLocaleString()}: ${b.why}`))), 'Nothing was blocked lately.'),
    ];
  },

  async activity() {
    const a = await api('GET', '/activity'), when = (t) => new Date(t).toLocaleString();
    return [
      h('h1', null, 'Activity'), h('h2', null, 'Risky actions'),
      list(a.approvals.map((x) => h('details', null, h('summary', null, h('span', { class: x.allowed ? 'good' : 'bad' }, x.allowed ? 'Allowed' : 'Stopped'), ` ${x.agent}: ${x.tool}, ${when(x.ts)}`), h('pre', null, x.summary), x.why && h('p', null, x.why))), 'Nothing needed approval yet.'),
      h('h2', null, 'Messages handled'),
      list(a.turns.map((x) => h('div', null, h('strong', null, x.agent), when(x.ts), !x.ok && h('span', { class: 'bad' }, ' failed'),
        h('small', null, `${x.model}, ${x.steps} steps in ${Math.round((x.ms || 0) / 1000)} s, ${(x.prompt_tokens + x.completion_tokens).toLocaleString()} tokens${x.tools && x.tools.length ? `. Used ${x.tools.join(', ')}` : ''}`))), 'No messages yet.'),
    ];
  },

  async settings(raw) {
    if (raw) {
      const { text } = await api('GET', '/config'), t = h('textarea', { value: text });
      return [back('#/settings', 'Settings'), h('h1', null, 'config.toml'), h('p', { class: 'faint' }, 'Every setting there is. It is checked before saving, and the old version is kept as config.toml.bak.'),
        field('Contents', t), h('div', { class: 'row save' }, action('Save changes', async () => { await api('PUT', '/config', { text: t.value, was: text }); go('#/settings/file'); }, { kind: 'main', ok: 'Changes saved' }))];
    }
    const s = await api('GET', '/settings');
    const what = { main: 'Thinking and planning', small: 'Quick jobs', vision: 'Looking at images', background: 'Learning from chats', embedding: 'Searching memory' };
    // Only what can be chosen; what is chosen already stays in the list.
    const fill = (select, offer, now) => {
      const all = now && !offer.includes(now) ? [now, ...offer] : offer, none = option('', 'Choose a model', now || '');
      none.disabled = true;
      select.replaceChildren(none, ...all.map((m) => option(m, m === 'built-in' ? 'built-in (on this machine)' : m === 'none' ? 'none (words only)' : m, now)));
    };
    // Some providers don't list their models for memory search: then the id can be typed.
    const other = h('input', { 'aria-label': 'Model id for searching memory', placeholder: 'Model id', autocapitalize: 'none', autocorrect: 'off', spellcheck: 'false' });
    const typing = () => { other.hidden = models.find(([r]) => r === 'embedding')[1].value !== '?'; };
    const fillAll = (offer, now) => { for (const [r, i] of models) fill(i, { embedding: offer.search, vision: offer.vision }[r] || offer.chat, now[r]); if (offer.type_search) models.find(([r]) => r === 'embedding')[1].append(option('?', 'Another model of the provider…', '')); typing(); };
    const models = Object.keys(s.models).map((r) => [r, h('select', { onchange: () => typing() })]);
    fillAll(s.offer, s.models);
    const sleep = h('input', { type: 'time', value: s.automation.sleep_at }), learn = h('input', { type: 'number', inputmode: 'numeric', min: 0, value: s.automation.learn_after_minutes }), beat = h('input', { type: 'number', inputmode: 'numeric', min: 0, value: s.automation.heartbeat_minutes }), doc = h('input', { type: 'number', inputmode: 'numeric', min: 0, value: s.automation.doctor_hours });
    const rpm = h('input', { type: 'number', inputmode: 'numeric', min: 1, value: s.requests_per_minute }), wait = h('input', { type: 'number', inputmode: 'numeric', min: 30, value: s.approval_timeout_secs });
    // A server of the owner's own is only in config.toml.
    const kinds = s.providers.some((p) => p.kind === s.provider) ? s.providers : [...s.providers, { kind: s.provider, title: 'Your own server' }];
    const provider = h('select', null, kinds.map((p) => option(p.kind, p.title, s.provider))), hint = h('p', { class: 'faint' }, s.no_offer && `The provider’s list of models could not be loaded: ${s.no_offer}`);
    provider.addEventListener('change', async () => {
      const p = kinds.find((k) => k.kind === provider.value);
      if (p.kind === s.provider) { hint.textContent = s.no_offer || ''; return fillAll(s.offer, s.models); }
      fillAll({ chat: [], vision: [], search: [] }, {});
      hint.textContent = `Asking ${p.title} for its models…`;
      let text = `Choose which of ${p.title}’s models to use. Agents with a model of their own go back to “main”.`, offer;
      try { offer = await api('GET', `/settings/models?provider=${p.kind}`); } catch (e) { text = `${e.message}. Get a key from ${p.page}.`; }
      // They may have gone on to another one meanwhile.
      if (provider.value !== p.kind) return;
      hint.textContent = text;
      if (offer) fillAll(offer, {});
    });
    return [
      h('h1', null, 'Settings'), h('h2', null, 'Models'),
      field('Provider', provider), hint,
      models.map(([r, i]) => field(what[r] || r, i, what[r] && `Used as “${r}”.${r === 'embedding' ? ' “built-in” runs on this machine: free, no key, English only. Other languages are found by words.' : ''}`)),
      other,
      field('Model calls per minute, at most', rpm),
      h('h2', null, 'On its own'),
      field('Sort memories every night at', sleep, 'Empty turns this off, and all learning from chats.'), field('Learn from a chat once it is quiet for … minutes', learn, '0: only at night. Each time uses model calls, which some providers bill.'), field('Go through checklists every … minutes', beat, '0 turns this off. Each time uses model calls.'),
      field('Check its own health every … hours', doc, '0 turns this off.'),
      h('h2', null, 'Approvals'), field('Wait for your answer, in seconds', wait, 'After this, the action is refused.'),
      h('div', { class: 'row save' }, action('Save changes', async () => {
        await api('PUT', '/settings', { provider: provider.value, models: Object.fromEntries(models.map(([r, i]) => [r, i.value === '?' ? other.value.trim() : i.value])), automation: { sleep_at: sleep.value, learn_after_minutes: Number(learn.value), heartbeat_minutes: Number(beat.value), doctor_hours: Number(doc.value) }, requests_per_minute: Number(rpm.value), approval_timeout_secs: Number(wait.value) });
        go('#/settings');
      }, { kind: 'main', ok: 'Changes saved' }), h('a', { class: 'button', href: '#/settings/file' }, 'Edit config.toml')),
      h('h2', null, 'Access'), h('p', null, `Address: ${s.address}`), h('p', null, `Linked Tailscale logins: ${s.logins.join(', ') || 'none'}. Send /setup to your lead bot to link another device.`),
    ];
  },

  // Only linked on phones.
  more: async () => [h('h1', null, 'More'), list(Object.entries(names).filter(([k]) => !near.includes(k)).map(([k, t]) => h('a', { class: 'tile', href: `#/${k}` }, icon(k), h('strong', null, t))))],
};

const near = ['overview', 'agents', 'skills', 'memory']; // tabs on a phone; the rest is under More
const names = { overview: 'Overview', agents: 'Agents', skills: 'Skills', mcp: 'MCP servers', memory: 'Memory', sites: 'Sites', schedule: 'Schedule', keys: 'Keys', activity: 'Activity', settings: 'Settings' };
const back = (to, text) => h('p', null, h('a', { class: 'back', href: to }, `Back to ${text[0].toLowerCase()}${text.slice(1)}`));
const missing = (kind, to) => [h('h1', null, `This ${kind} doesn’t exist`), h('p', null, 'It may have been removed or renamed.'), h('a', { class: 'button', href: to }, 'Show all')];

async function restart() {
  await api('POST', '/restart');
  toast('Restarting…');
  for (let i = 0; i < 40; i++) {
    await new Promise((r) => setTimeout(r, 1500));
    try { if (!(await api('GET', '/overview')).restart_needed) { toast('Karta is back'); return go('#/overview'); } } catch { /* not up yet */ }
  }
  throw new Error('Karta has not come back yet. Look at the logs: journalctl -u karta -e');
}

// ---- frame ----------------------------------------------------------------

function gate(message) {
  spine.hidden = true;
  document.body.className = 'out';
  page.replaceChildren(h('div', { class: 'gate' }, h('h1', null, 'Karta'), message && h('p', { class: 'bad' }, message),
    h('p', null, 'To sign in, send /console to one of your bots and open the link it answers with.'), h('p', { class: 'faint' }, 'On the machine itself, run karta console.')));
}

async function render() {
  const [view, ...args] = location.hash.replace(/^#\/?/, '').split('/').map(decodeURIComponent);
  const name = pages[view] ? view : 'overview', mine = (here = location.hash);
  document.body.className = '';
  spine.hidden = false;
  spine.replaceChildren(h('b', null, 'Karta'),
    ...Object.entries(names).map(([k, t]) => h('a', { href: `#/${k}`, class: near.includes(k) ? '' : 'far', 'aria-current': k === name && 'page' }, icon(k), t)),
    h('a', { href: '#/more', class: 'near', 'aria-current': !near.includes(name) && 'page' }, icon('more'), 'More'));
  document.title = `${names[name] || 'More'} – Karta`;
  let content;
  try { content = await pages[name](...args); } catch (e) {
    if (!localStorage.getItem(KEY)) return;
    content = [h('h1', null, names[name]), h('p', { class: 'bad' }, e.message), h('button', { type: 'button', onclick: render }, 'Try again')];
  }
  if (mine !== location.hash) return; // moved on meanwhile
  dirty = false;
  const bar = h('div');
  page.replaceChildren(bar, ...[content].flat(9).filter(Boolean));
  page.focus({ preventScroll: true });
  scrollTo(0, 0);
  api('GET', '/overview').then((o) => {
    if (o.restart_needed) bar.replaceChildren(h('div', { class: 'notice' }, h('p', null, 'Some changes to agents or settings apply after a restart.'), action('Restart now', restart, { sure: 'Restart now? Tasks in progress are stopped.' })));
  }).catch(() => {});
}

page.addEventListener('input', () => (dirty = true));
addEventListener('beforeunload', (e) => { if (dirty) e.preventDefault(); });
addEventListener('hashchange', () => {
  if (location.hash === here) return;
  if (dirty && !confirm('Leave without saving your changes?')) { history.replaceState(null, '', here || '#/'); return; }
  start();
});

async function start() {
  const link = location.hash.match(/^#([0-9a-f]{64})$/);
  if (link) {
    history.replaceState(null, '', '/console#/overview');
    const r = await fetch('/console/sign-in', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ link: link[1] }) }).catch(() => null);
    const v = r && (await r.json().catch(() => null));
    if (!r || !r.ok) { if (!localStorage.getItem(KEY)) return gate((v && v.error) || 'Could not sign in.'); } else localStorage.setItem(KEY, v.session);
  }
  if (!localStorage.getItem(KEY)) return gate();
  return render();
}
start();
