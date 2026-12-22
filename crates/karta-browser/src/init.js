(() => {
  // A real dialog would freeze the page. Record it and answer instead:
  // "Cancel", unless the owner approved accepting it.
  const K = (window.__karta = window.__karta || { dialogs: [] });
  window.alert = (m) => { K.dialogs.push(`alert: ${m}`); };
  window.confirm = (m) => { const yes = !!K.accept; K.dialogs.push(`confirm: ${m} → answered ${yes ? 'OK' : 'Cancel'}`); return yes; };
  window.prompt = (m) => { K.dialogs.push(`prompt: ${m} → answered Cancel`); return null; };
  window.open = (u) => { if (u) location.href = u; return window; };
})()
