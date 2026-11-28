# neo-local

Local build of the BrowserOS neo server (`claw-server`) with two patches on top of the
upstream release tag:

- **Profiles on the free plan.** Upstream 0.0.104 withholds `browser_profiles` and
  `browser_target` without the paid ultrafast plan. `withheld_features()` returns nothing here.
- **No blank tabs from failed opens.** Opening several pages at once into one tab group could
  fail with `group_out_of_scope` after the tab was created, leaving `about:blank` tabs. The
  grouping step is retried, and a tab that still cannot be grouped is closed.

The build reports version `0.0.999`. The browser runs the highest installed server version
and only downloads a newer one, so its updater does not replace this build.

Update to a new upstream release: `neo-local/update.sh` (rebases, builds, installs, restarts neo).
Go back to the official server: put the official version (for example `0.0.104`) into
`~/Library/Application Support/BrowserClaw/.browseros/BrowserClawServer/current_version`,
delete `versions/0.0.999`, restart neo.
