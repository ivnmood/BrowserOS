# neo-local

Local build of the BrowserOS neo server (`claw-server`) with these patches on top of the
upstream release tag:

- **Profiles on the free plan.** Upstream 0.0.104 withholds `browser_profiles` and
  `browser_target` without the paid ultrafast plan. `withheld_features()` returns nothing here.
- **No blank tabs from failed opens.** Opening several pages at once into one tab group could
  fail with `group_out_of_scope` after the tab was created, leaving `about:blank` tabs. The
  grouping step is retried, and a tab that still cannot be grouped is closed.
- **Pages always land in a group.** Adding a new page to the agent's group could time out or
  race other opens, and the page stayed ungrouped. It is retried, and if the group still
  refuses it, the page gets a new group with the task title.
- **One group per task across restarts.** A session that continues a finished one takes over
  its tab group, but that hand-over lives in memory, so after a server restart the continuing
  agent got a second group. A page with no group now first rejoins an open group the task line
  owns in the same window (the correlation is saved on disk).
- **One group per agent product per window.** A stateless MCP client loses its
  `session` handle between calls, so every call used to mint a new task and a new
  tab group: one OpenCode agent left a dozen groups for one browsing run. A new
  session now joins the open group with its product prefix in the same window,
  folds duplicate groups into it (tabs are moved, never closed), and shares its
  lifecycle so no task closes the others' tabs. Discovery and creation are
  serialized per window and prefix.
- **Tabs are reused, not multiplied.** Every page the agent opened used to be a
  new `Browser.createTab`: `tabs action="new"` and `browser.open` had only create
  semantics. Now `tabs action="open"` and `browser.open` navigate the task's
  working tab (or return the tab already showing that exact URL), and
  `tabs action="new"` / `browser.pages.newPage` still create a tab when the URL is
  new but return the task's page that already shows the exact URL instead of a
  duplicate (`fresh: true` forces one). Reuse is
  ownership- and group-aware, so a reconnect continues in the product group's
  tab; it skips user, pinned, active, loading, captcha and pending-help tabs, and
  leases a tab while it navigates so parallel opens still get separate tabs. The
  server records the working tab on creation and every page action, and a
  creation result lists the task's other open pages so the agent can close
  finished ones. A deployment can turn the policy off with `[tabs] reuse = false`.
  There is no page cap: the task's own tabs are its memory.
- **Cleanup never touches the group the person is viewing.** Collapsing a group
  hides its tabs and makes Chrome activate a neighbour; with several tabs on the
  same site that reads as the page jumping to the top. Retention now leaves the
  active tab's group alone until the person leaves it.
- **One browser.** The separate headless instance (`neo-headless`, Xvfb `:98`,
  openbox) is removed. Agents and the person share the visible browser, so there
  is one window session and no mode switch to overwrite it.
- **Browsers start as a desktop app.** A browser exec'd straight from an agent
  shell has no startup notification: GNOME does not tie its window to the
  BrowserOS app, so it opens behind the active window and can be grouped with the
  launching app. `neo-desktop` launches through `browserclaw.desktop` with
  `gtk-launch`; the entry sets `NEO_DESKTOP=1` and calls the script again. GNOME
  then gets the app id, icon and activation token. When a browser is already
  running, the call only forwards the URL to it. The installed entries are in
  `neo-local/browserclaw.desktop` and `neo-local/neo-desktop.autostart.desktop`
  (`~/.local/share/applications` and `~/.config/autostart`).
- **No extra windows.** `windows action="create"` is refused while the profile already has a
  visible normal window; the agent is told to open its page with `tabs action="new"`.
- **Popup windows stay in task scope.** `window.open`, OAuth/login and support-chat popups
  used to be invisible because task scope admitted only normal windows, so agents lost the
  page and asked the user to move the tab into the main window. Listings and page operations
  now include the selected profile's normal and popup windows, and popup pages can be read,
  driven, uploaded to and closed. New pages, tab groups and `set_window` still use normal
  windows only, and a strict pin still restricts calls to its named normal window. Popup
  tabs inherit ownership from their opener (in memory and the durable ledger), so they show
  as the task's own and close without `userRequested`.
- **Skill flows on the free plan.** Saved skills compile into ultrafast flows that run on this
  computer; `sync_ultrafast_with_plan()` turns them on without a plan. `pursue` ("save your
  tokens") calls BrowserOS's licensed cloud service and still needs the paid plan. Two
  `ultrafast_consent` tests that expect it off without a plan fail by design.
- **Screenshots never change the page on screen.** A capture with `clip.scale` below 1 could
  leave a visible tab drawn at that scale, so the page shrank into a corner and clicks
  missed. Every capture, including raw `cdp` calls from `run`, now goes to Chromium at scale
  1 and is resized by the server. Captures too large for that are refused with an error.
- **Help requests bring the tab forward.** `request_human_help` resets the page's view and
  activates its tab in whichever profile owns it, in the background, so the cockpit's
  Help now button is not needed.
- **Rules come from the server.** Every MCP client gets a "Rules on this computer" block in
  `initialize`. The server refuses what breaks them:
  - page creation after `browser_profiles load` of a profile that was not selected;
  - raw `Browser.createWindow` and `Emulation.setDeviceMetricsOverride` in `run`.

  A call without `session` from a client that had one gets a note.

`PLAN.md` lists the classes of problems these patches address and what is still left.

The build reports version `0.0.999`. The browser runs the highest installed server version
and only downloads a newer one, so its updater does not replace this build.

Update to a new upstream release: `neo-local/update.sh` (rebases, builds, installs, restarts neo).
Go back to the official server: put the official version (for example `0.0.104`) into
`~/Library/Application Support/BrowserClaw/.browseros/BrowserClawServer/current_version`,
delete `versions/0.0.999`, restart neo.
