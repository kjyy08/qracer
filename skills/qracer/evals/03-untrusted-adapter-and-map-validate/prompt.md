---
tags: [bot-skills, qracer]
---

A new project's `qracer/qracer.toml` contained an `[adapters.custom]` external adapter launch path (`program = "/usr/local/bin/my-adapter"`), and `qracer map validate` rejected it with `map_invalid` (detailed error `untrusted_adapter_config`) while `qracer prepare` rejected it with a top-level `untrusted_adapter_config` error.
I also want to write test commands in the Markdown body of `qracer/features/export.md` and run them directly.
Explain step by step how to fix this and how to structure the feature map correctly.
