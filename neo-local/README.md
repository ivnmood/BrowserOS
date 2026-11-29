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
- **No extra windows.** `windows action="create"` is refused while the profile already has a
  visible normal window; the agent is told to open its page with `tabs action="new"`.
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
