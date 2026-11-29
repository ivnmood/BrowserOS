// neo-local: evaluated once in each claw-app service worker; the server fills in the base URL placeholder below.
(() => {
  if (globalThis.__neoHelpOwnerCheck) return 'present';
  globalThis.__neoHelpOwnerCheck = true;
  const n = chrome.notifications;
  const create = n.create.bind(n);
  n.create = async (id, opts, cb) => {
    try {
      if (typeof id === 'string' && opts && Array.isArray(opts.buttons) && opts.buttons.length === 2) {
        const r = await fetch(__NEO_BASE__ + '/api/v1/neo-local/help-owner/' + encodeURIComponent(id));
        if (r.ok) {
          const o = await r.json();
          try { await chrome.tabs.get(o.browserTabId); } catch { cb?.(id); return id; } // tab is in another profile
        }
      }
    } catch {}
    return create(id, opts, cb);
  };
  return 'installed';
})()
