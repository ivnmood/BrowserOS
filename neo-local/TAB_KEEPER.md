# Tab Keeper in claw-server: contract

This replaces the Tab Keeper browser extension (`~/Projects/neo-tab-keeper`, read its `SPEC.md`
and `lib/logic.js`) with a server module. The server sees both profiles, knows which agent task
owns each tab, and keeps state in its own database.

All paths are relative to `packages/browseros-agent/`.

## Facts already verified on this machine

- CDP has no tab discard. The claw-app component extension
  (`chrome-extension://pjimfkbpehlcllblajnpfamdfjhhlgkc/`) runs one service worker per profile, and
  that worker has `chrome.tabs.discard`, `chrome.tabs.query` and `chrome.system.memory`.
- `Browser.getTabs` `tabId` equals the `chrome.tabs` id in that profile's worker (checked: 89/89 and
  49/49 tabs matched).
- Each worker target carries `browserContextId`. A tab's profile is `liveBrowserContextId`, or
  `browserContextId` when that is absent. The tab must be discarded through the worker of the same
  context.
- `services/extension_updates.rs:96-260` already attaches to that worker and evaluates JS
  (`WorkerAttachment`, `detach_worker`). Reuse that code: move it into a shared helper. Do not copy it.

## Mode

- Add a config knob `tab_keeper`: `off` | `shadow` | `on`. The default is `shadow`. Hosted mode is
  always `off`.
- `shadow`: take and store snapshots, and log every action the module would take at `info` with the
  prefix `tab_keeper would:`. It changes nothing in the browser.
- `on`: take the actions.

## Module layout (`apps/claw-server/src/services/tab_keeper/`)

- `logic.rs`: pure functions, ported from `lib/logic.js` with the same thresholds, plus unit tests.
  No I/O.
  - `norm_url`, `overlap`, `is_present` (0.6), `find_missing_windows`, `is_shrink` (`>=5` tabs and
    under 50%), `should_push_history` (30 min), `HISTORY_MAX = 20`, `is_agent_group_title`,
    `is_stray_blank` (90 s).
  - The parked-page prefix is not used here: there is no parked page in the server.
- `bridge.rs`: `ExtensionTabs`, per browser context:
  - `async fn discard(&self, session: &BrowserSession, context: &str, tab_id: i64) -> Result<bool>`
    returns false if the tab is active or already discarded.
  - `async fn query(&self, session, context) -> Result<Vec<ExtTab>>`, where
    `ExtTab { id, discarded, last_accessed_ms: Option<f64>, audible, auto_discardable, active, pinned, url, group_id }`.
  - `async fn memory(&self, session, context) -> Result<MemoryInfo { capacity, available }>`.
  - It finds the worker by `Target.getTargets` (type `service_worker`, url prefix,
    `browserContextId == context`).
  - If no worker exists for a context, return `BridgeError::NoWorker`. The caller logs it once per
    context and skips that context.
  - Every attach is detached afterwards. Each evaluate has a 3 s timeout.
- `snapshot.rs`:
  - `collect(session) -> Result<Vec<ProfileSnapshot>>`. It reads `Browser.getTabs`,
    `Browser.getTabGroups` and `WindowManager::list()`, and groups the result by profile.
  - `ProfileSnapshot { profile_key, profile_name, taken_at_ms, windows: Vec<WinSnap> }`.
  - `WinSnap { focused, tabs: Vec<TabSnap { url, title, pinned, group_key: Option<String> }>, groups: Vec<GroupSnap { key, title, color, collapsed }> }`.
  - `profile_key` is the stable `browserProfileId` (the directory, for example `Default`), never the
    context id, which changes on every browser start.
  - It covers normal windows only. Tabs with ignored URLs are kept in the snapshot, but `logic`
    ignores them when matching.
- `store.rs`, built on a new `db/tab_snapshots.rs`, with migration `m0032_add_tab_snapshots`:
  - Table `tab_snapshots(id INTEGER PK, profile_key TEXT, kind TEXT 'current'|'history', taken_at_ms INTEGER, json TEXT)`
    plus `tab_keeper_meta(key TEXT PK, value TEXT)` for `last_push_ms:<profile>`.
  - API: `current(profile)`, `history(profile)` (newest first, up to 20), `write_current(profile, snap)`
    (applies the shrink and history rules from `logic`), `get(id)`.
- `mod.rs`: `TabKeeper` service, spawned in `runtime.rs` with the `extension_updates.rs` pattern
  (`start(self: &Arc<Self>, ..., cancel) -> JoinHandle`). It is stored in `AppState` as
  `tab_keeper: Arc<TabKeeper>`.
  - Snapshot loop: subscribe to `Target.targetCreated`, `targetInfoChanged` and `targetDestroyed`
    (pattern: `tab_registry.rs:110-145`, resubscribe on a new connection epoch). Debounce 2 s, then
    `collect` and `write_current`.
  - Also take a snapshot every 60 s.
  - Writes are frozen while the startup check is pending.

## Behaviors

### 1. Startup and crash recovery

- **Detecting a browser start.** The server is a child of the browser. A browser start means the
  parent process (`getppid()`) started less than 120 s before the server's first connection. Read the
  start time with `sysctl` `KERN_PROC_PID` (`kp_proc.p_starttime`) through `libc`.
  - On a start like that, run the startup check once.
  - A server restart without a browser restart does not run it.
- **Startup check.** It matches `SPEC.md` §3.
  - Wait until the tab count is stable for 4 s, or 25 s at most.
  - Then, per profile, take `missing = find_missing_windows(stored current, live urls)`.
  - Restore every missing window: `Browser.createWindow` with that profile's `browserContextId`.
    The first tab goes in by url. Then `createTab` with `background: true` for each tab, in order,
    keeping pins. Re-create the groups through `Browser.createTabGroup` and `Browser.updateTabGroup`
    (title, color, collapsed).
  - Discard each restored tab through the bridge as soon as it exists. Do not wait for the page to
    finish loading.
  - The NTP case from the spec: if the profile has one window with a single new-tab page, restore into
    that window and close the NTP afterwards.
- **Duplicate guard.** For 5 minutes after the server restores windows, a new window that overlaps one
  of them by 80% or more means the user pressed the browser's Restore. Close the server's copy.
- **Lazy start.** Same window as the spec: 90 s, with tabs created in the first 15 s included. Every
  tab that is not active, plays no audio, has an http(s) URL and is not yet discarded gets discarded.
  - Re-scan every 2 s while the window is open.
  - A tab the user activates leaves the set.

### 2. Agent tabs (smarter than the extension)

- **Task ended.** When a session ends (a completion hook), discard that session's open tabs. Skip the
  active tab, audible tabs, and any tab with pending help.
  - The tabs come from `SessionTabLedger::list_open_session_tabs` and from the session's tab group.
  - `Sessions::set_completion_hook` is a `OnceLock` with a single closure (`app.rs:325-337`). Turn it
    into a list of hooks with `add_completion_hook`, and keep the current consumers.
- **Idle agent tabs.** A tab that an agent session owns, or that sits in a group whose title matches
  `is_agent_group_title`, and was not accessed for 15 min (`last_accessed_ms`) gets discarded.
  - Skip it if the owning session has `active_dispatch_count() > 0`, or if help is pending on it.
- **Stray blank tabs.** A tab stays at `about:blank` for 90 s, is in an agent group or no group, is
  not active, not pinned, not in a user group, and is not the last tab of its window: close it.
- **Low memory.** Every 30 s, read `chrome.system.memory` through any one worker. If
  `available / capacity < 0.12`, discard up to 10 tabs per tick, least recently accessed first,
  across both profiles, until the ratio is above 0.18.
  - Skip active, audible and pinned tabs, tabs with pending help, and tabs of sessions with active
    dispatches.
  - The user's own tabs are included, as with Chrome's Memory Saver. Log each one.

### 3. HTTP and page

- `GET /api/v1/tab-keeper/state`: mode, last snapshot time per profile, bridge status per profile,
  counters for discarded, closed and restored tabs, and the last error.
- `GET /api/v1/tab-keeper/snapshots?profile=`: current plus history (id, time, window count, tab
  count, the first 3 group titles).
- `POST /api/v1/tab-keeper/snapshots/{id}/restore`: restore that snapshot's windows as new windows,
  discarded.
- `POST /api/v1/tab-keeper/unload-others` with body `{windowId}`: discard every tab in that window
  except the active one.
- `GET /tab-keeper`: one self-contained HTML page (`include_str!`) that shows the state and the list,
  with Restore and "Unload other tabs" buttons.
- The POST routes reject requests that carry a web `Origin`, with the same check as plan paths
  (`api/http/mod.rs:~347`). The page uses same-origin fetch.

### 4. Import from the extension (once)

- On first start, when `tab_snapshots` is empty: for each profile whose context has a Tab Keeper
  worker (`chrome-extension://poblmancknpdekkocnompjnnplinkkij/`), read
  `chrome.storage.local.get(['current','history'])` there and store it as that profile's current and
  history.
- Unwrap the parked-page URLs (`?u=`).

## Out of scope for the module

- Agent guards (closing other tasks' groups) and blank tabs left by failed opens. Those are fixed in
  the tool and open-page paths, not here.

## Acceptance

- `cargo test -p claw-server tab_keeper` covers:
  - `logic` parity with `test/logic.test.js`;
  - store shrink and history rules on an in-memory database;
  - the bridge against a mock CDP;
  - the startup decision (parent start time) as a pure function.
- `cargo build --release -p claw-server`.
- `cargo fmt --check -p claw-server`.
