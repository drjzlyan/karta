(() => {
  const K = (window.__karta = window.__karta || { dialogs: [] });
  const visible = (e) => {
    const r = e.getBoundingClientRect(), s = getComputedStyle(e);
    return r.width > 1 && r.height > 1 && s.visibility !== 'hidden' && s.display !== 'none';
  };
  const clean = (s, n) => (s || '').replace(/\s+/g, ' ').trim().slice(0, n);
  const label = (e) =>
    clean(e.getAttribute('aria-label') || (e.labels && e.labels[0] && e.labels[0].innerText) ||
      (['INPUT', 'TEXTAREA', 'SELECT'].includes(e.tagName)
        ? e.placeholder || (['submit', 'button'].includes(e.type) ? e.value : '') || e.name
        : e.innerText) || e.title || (e.querySelector && e.querySelector('img[alt]') || {}).alt || '', 120);
  K.snapshot = (max) => {
    const sel = 'a[href],button,input:not([type=hidden]),textarea,select,summary,[role=button],[role=link],[role=tab],' +
      '[role=menuitem],[role=checkbox],[role=option],[role=combobox],[contenteditable=true],[onclick]';
    K.refs = [];
    const items = [];
    for (const e of document.querySelectorAll(sel)) {
      if (!visible(e)) continue;
      if (e.target === '_blank') e.target = '_self';
      const n = K.refs.push(e);
      const kind = e.tagName === 'A' ? 'link' : e.tagName === 'INPUT' ? 'input:' + e.type : e.getAttribute('role') || e.tagName.toLowerCase();
      let line = `[${n}] ${kind} "${label(e)}"`;
      if (e.disabled) line += ' (disabled)';
      if (e.type === 'checkbox' || e.type === 'radio') line += e.checked ? ' (checked)' : '';
      else if (e.type === 'password') line += e.value ? ' = ••••' : '';
      else if (e.tagName === 'SELECT') line += ` = "${clean((e.selectedOptions[0] || {}).text, 60)}" options: ${[...e.options].slice(0, 20).map((o) => clean(o.text, 40)).join(' | ')}`;
      else if ('value' in e && e.value && e.tagName !== 'BUTTON' && e.type !== 'submit') line += ` = "${clean(e.value, 80)}"`;
      items.push(line);
      if (items.length >= 150) break;
    }
    const text = (document.body ? document.body.innerText : '').replace(/\n\s*\n+/g, '\n').trim();
    const dialogs = K.dialogs.splice(0);
    return JSON.stringify({ url: location.href, title: document.title, text: text.slice(0, max), more: Math.max(0, text.length - max),
      items, dialogs, scroll: Math.round(100 * (scrollY + innerHeight) / Math.max(1, document.documentElement.scrollHeight)) });
  };
  K.describe = (ref) => {
    const e = (K.refs || [])[ref - 1];
    if (!e || !e.isConnected) return 'null';
    e.scrollIntoView({ block: 'center', behavior: 'instant' });
    const r = e.getBoundingClientRect(), x = r.x + r.width / 2, y = r.y + r.height / 2;
    const top = document.elementFromPoint(x, y);
    const submit = e.form && [...e.form.elements].find((b) => b.type === 'submit');
    return JSON.stringify({ x, y, label: label(e), submit: submit ? label(submit) || 'submit' : '',
      type: e.type || '', tag: e.tagName, covered: !(top && (e.contains(top) || top.contains(e))) });
  };
  K.focus = (ref) => { const e = K.refs[ref - 1]; e.focus(); if (e.select) e.select(); else getSelection().selectAllChildren(e); return document.activeElement === e || e.contains(document.activeElement); };
  K.click = (ref) => { K.refs[ref - 1].click(); };
  K.choose = (ref, want) => {
    const e = K.refs[ref - 1];
    const o = [...(e.options || [])].find((o) => clean(o.text, 200).toLowerCase() === want.toLowerCase() || o.value === want);
    if (!o) return false;
    e.value = o.value;
    e.dispatchEvent(new Event('input', { bubbles: true }));
    e.dispatchEvent(new Event('change', { bubbles: true }));
    return true;
  };
})()
