---
tags: [bot-skills, qracer]
---

I'm verifying the save flow of a local web page `http://localhost:3000/` with the `qracer` web adapter (`--adapter web`).
- Right after running `act --expect` and passing, I tried to press the next button with the same ref I had saved earlier (`@2:e8`) and got a `stale_ref` error.
- The final `summary.json` shows `returned: "all"`, `conditions: "not_checked"`, `evidence: "complete"`, `counts: { returned: 4, unsupported: 1, skipped: 1, failed: 0 }`, and `manifest.json` has SHA-256 hashes recorded for everything.
In this state, explain how to resolve the `stale_ref`, and decide whether the final QA report may say "everything succeeded and the screen content is proven true".
