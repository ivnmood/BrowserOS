# neo-local: architecture plan

The goal is that each class of problem below stops being possible. Fixing each bug as it shows up is not enough.

The principle: **the server is the only point every agent passes through.** Rules, checks and cleanup belong there. Per-client instruction files (`CLAUDE.md`, `AGENTS.md`) only repeat them.

## Class A. Agents break rules or don't know them

What happened:
- opencode created an extra window.
- qoder had no rules at all.
- agents start a second group and drop their `session` handle.

Root cause: the rules exist only in some clients' instruction files, and nothing in the tools enforces them.

Changes:

1. **Rules inside the server.**
   - Add a short "neo-local rules" block to the server `instructions` that every MCP client receives on `initialize`.
   - Rewrite the descriptions of `windows`, `tabs`, `browser_profiles` and `browser_target` so the right path is the obvious one.
2. **Checks in the tools.** A rule that can be broken will be broken, so the server refuses the call and says what to do instead.
   - `windows create` is refused while the profile has an open window. Done in `980bac3fe`.
   - `browser_profiles load` does not choose a profile. When an agent loads a profile without selecting it, the result says so, plus the exact `browser_target set` call to make. A page call made right after loading a non-default profile is refused with that same hint, because otherwise the task silently opens pages in Work.
   - A missing `session` from a client that has been given one gets a warning in the result: "you lost your session; pass X". The server can see this from the client and the time gap.
3. **Shorter client files.** `CLAUDE.md` and `AGENTS.md` keep a single line: "follow the neo server's rules". They no longer duplicate the rule text, so the copies cannot drift apart.

Done when: an agent with an empty instructions file can't create a window, open pages in the wrong profile, or start a second group for its task.

## Class B. Actions that only work inside one profile

What happened: Help now said "No tab with id", and the notification appeared in the wrong profile.

Root cause: the cockpit (the claw-app extension) runs separately in every profile and addresses tabs by a `chrome.tabs` id that is only valid inside its own profile. The server sees every profile over CDP.

Changes:

1. Add a server endpoint `POST /api/v1/tabs/{targetId}/focus`. It runs `Target.activateTarget`, then `Browser.setWindowBounds` / focus on the right window.
2. Change the cockpit and notifications in claw-app:
   - bring tabs forward only through that endpoint;
   - show a help request's notification only in the profile that owns the tab.

**Decision needed.** claw-app is built into BrowserOS neo.app as a component extension. Two ways to change it:

- (a) Rebuild claw-app and replace it inside neo.app with an ad-hoc signature, using a script like `update.sh`. Every browser update overwrites it, so the script has to run again after each one.
- (b) Leave the cockpit alone and fix only on the server side: when an agent waits for help, the server brings its tab forward and draws attention to that window itself. This needs no change to the browser bundle. Help now in the cockpit would still be broken, but you would no longer need it.

Recommendation: (b) now, and (a) only if the cockpit is still needed.

## Class C. Temporary states nobody undoes, and failures nobody sees

What happened:
- tabs without a group;
- a page shrunk into the corner.

The page case, reproduced live on 2026-11-29: a single `screenshot` call with `size` (1200×700) on a visible tab produced a `Page.captureScreenshot` with `clip.scale` of about 0.29. Chromium scales the tab's view to take that capture and sometimes leaves it scaled. The renderer still reports full size; only the on-screen surface shrinks, and clicks miss.

The live-preview hypothesis was tested and rejected: unloading the cockpit tab did not change anything. Agents can cause the same effect with a raw `Emulation.setDeviceMetricsOverride` from `run`; 12 such calls exist in the history.

Changes:

1. **Confirm the hypothesis before fixing anything.**
   - Experiment on a test tab: start the capture at 640, bring the tab forward, then measure the drawn area by screenshotting that window only.
   - Stop the capture and check that the page recovers.
2. **The rule: no capture may change what the user sees.**
   - A tab the user is looking at, or one handed to a human for help, is never captured at reduced size.
   - Its preview is taken from screenshots instead.
   - When a tab becomes active, the server stops its captures.
3. **Every temporary state has an owner and a guaranteed undo.** This covers emulation, focus emulation, background color and captures. The undo happens on success, on error and on cancellation.
4. **A server-side sweep** every N seconds finds and fixes leftovers:
   - agent tabs without a group are put back into their task's group (the task is looked up by the persisted tab ownership);
   - an emulation or capture on a tab with no active operation is removed.
5. **Failures are visible.** Grouping, cleanup and undo errors appear in the next tool result for that agent and in the cockpit, not only in the log.

## Class D. State that lives only in memory

What happened: a second group after restarting the server.

Changes:
- Audit `services/sessions` for state that a continuing task needs: group hand-over, task names, retained groups.
- Persist that state next to `target_bindings`.
- The group part is partly done in `ce1409e6c`.

## Class E. Every agent step leaves a tab

What happened: one research task left a tab per page; a stateless reconnect left
another tab for the same work, even after the group was merged.

Root cause: the page-opening tools had only create semantics. `tabs new` and
`browser.open` both called `Browser.createTab`; the only way back into an earlier
tab was `tabs list` or `browser.pages.list()` plus an explicit page id, which a
fresh run does not have. Group continuity kept the tabs together but did not make
the next open reuse one.

Changes:

1. **A working tab per task.** The server records the tab a conversation created
   or last acted on. `tabs action="open"` and `browser.open` navigate it; an exact
   URL match returns the existing tab without a navigation. `tabs action="new"`
   and `browser.pages.newPage` remain the explicit extra-tab paths.
2. **Reuse is safe by construction.** Candidates come from the conversation's
   owned pages and its product group. User tabs, pinned tabs, active tabs,
   loading tabs, captcha tabs and tabs with pending help are skipped. A short
   lease makes two parallel opens in one script create separate tabs.
3. **The server owns it.** The policy is a host hook in `browseros-mcp` (the
   crate cannot see ownership) and the selection lives in `claw-server`'s page
   reuse module. Instructions and the skill say which action to choose, but the
   tool names and the server enforce the behavior even when an agent ignores the
   text.
4. **No hard cap; the task's own tabs are the memory.** A page budget was tried
   and removed: it blocks legitimate parallel work without teaching the agent
   what it already has. Instead, an explicit new-tab request returns the page
   already showing the exact URL (`fresh: true` forces a duplicate), and a
   creation result lists the task's other open pages so the agent can close
   finished ones itself.
5. **A rollback knob.** `[tabs] reuse = false` in the behaviour file restores the
   old create-on-open behavior without a rebuild.
Done when: a fresh session's first `tabs action="open"` continues in a tab of
the product group instead of creating one; `browser.open` in a run reuses the
task's working tab; parallel opens still get separate tabs; no non-explicit path
calls `Browser.createTab`; and `pages.newPage` at a URL the task already shows
returns that page instead of a duplicate.

## Order and checks

1. **A1–A2:** rules in the server plus checks in the tools. Tests: one per check. Live check: a script plays the part of a misbehaving agent.
2. **C1:** confirm the hypothesis about the shrunk page. Then C2–C5. Live check: the same experiment, run after the fix.
3. **B, option (b):** the server brings a waiting tab forward. Live check: a help request from a Personal tab.
4. **D:** the persistence audit, then the changes.
5. **A3:** shorten the client instruction files.

Each step is a separate commit in `neo-local` with tests. Everything is installed with one neo restart, run when no agents are active.
