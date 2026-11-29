// neo-local: evaluated in each claw-app service worker; the server fills in the base URL placeholder below.
// Every injection refreshes the base, so a wrapper installed before a server restart follows the new URL.
(() => {
  globalThis.__neoHelpBase = __NEO_BASE__;
  if (globalThis.__neoHelpOwnerCheck) return 'present';
  globalThis.__neoHelpOwnerCheck = true;
  const n = chrome.notifications;
  const create = n.create.bind(n);
  n.create = async (id, opts, cb) => {
    let skip = false;
    try {
      if (typeof id === 'string' && opts && Array.isArray(opts.buttons) && opts.buttons.length === 2) {
        const r = await fetch(globalThis.__neoHelpBase + '/api/v1/neo-local/help-owner/' + encodeURIComponent(id));
        if (r.ok) {
          const o = await r.json();
          if (o.continuation) skip = true; // same help as before: no new alert
          else {
            try { await chrome.tabs.get(o.browserTabId); } catch { skip = true; } // tab is in another profile
          }
        }
      }
    } catch {}
    // The callback runs outside the try: if it throws, create must not run and call it again.
    if (skip) { cb?.(id); return id; }
    return create(id, opts, cb);
  };
  return 'installed';
})()
