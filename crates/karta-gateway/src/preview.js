// Previews are kept apart from the console, so the browser gives them no
// storage and no cookies. Apps expect both: these last until the page reloads.
(() => {
  const storage = () => {
    const items = new Map();
    const api = {
      getItem: (k) => (items.has(String(k)) ? items.get(String(k)) : null),
      setItem: (k, v) => void items.set(String(k), String(v)),
      removeItem: (k) => void items.delete(String(k)),
      clear: () => items.clear(),
      key: (i) => [...items.keys()][i] ?? null,
    };
    return new Proxy(api, {
      get: (t, k) => (k === 'length' ? items.size : k in t ? t[k] : items.get(k)),
      set: (t, k, v) => (items.set(String(k), String(v)), true),
      has: (t, k) => k in t || items.has(k),
      deleteProperty: (t, k) => (items.delete(k), true),
      ownKeys: () => [...items.keys()],
      getOwnPropertyDescriptor: (t, k) =>
        items.has(k) ? { value: items.get(k), writable: true, enumerable: true, configurable: true } : undefined,
    });
  };
  for (const name of ['localStorage', 'sessionStorage']) {
    try { Object.defineProperty(window, name, { value: storage(), configurable: true }); } catch {}
  }
  const cookies = new Map();
  try {
    Object.defineProperty(document, 'cookie', {
      configurable: true,
      get: () => [...cookies].map(([k, v]) => `${k}=${v}`).join('; '),
      set: (text) => {
        const [pair, ...rest] = String(text).split(';'), at = pair.indexOf('=');
        const name = pair.slice(0, at).trim(), value = pair.slice(at + 1).trim();
        const age = rest.map((r) => r.trim().match(/^(max-age|expires)=(.*)$/i)).filter(Boolean);
        const gone = age.some(([, k, v]) => (k.toLowerCase() === 'expires' ? Date.parse(v) < Date.now() : Number(v) <= 0));
        if (gone) cookies.delete(name); else cookies.set(name, value);
      },
    });
  } catch {}
})();
