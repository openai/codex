---
name: match-settings-to-the-task
description: Adjust your own Codex settings to match the task. Use when the user asks for a settings change or their goals for depth, speed, cost, or parallel work may call for one.
---

Check `tools.codex_settings__list({})` against the task. Skip advice if your settings fit. If a requested change is unavailable, explain and continue.

Weigh depth against speed. Count only tasks that need to run together. When asked only for a plan, offer changes without starting workers.

For a requested change or clear mismatch, explain the benefit and downside in a progress update. Propose only the needed `updatable` fields in one call. Let the form explain the choices. Flag any mismatch with the requested duration.

```js
const reply = tools.codex_settings__update({
  max_concurrent_subagents: 8,
});
await yield_control();
text(await reply);
```

Keep working. Collect the result with `wait`. Respect refusals. Report what changed, for how long, and whether it was saved.
