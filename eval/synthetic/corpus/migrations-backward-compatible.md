---
name: migrations-backward-compatible
description: "Database migrations must stay backward compatible for one release"
metadata:
  type: feedback
---

Use expand/contract: add the new column, ship code that writes both, remove the old column one release later. The previous app version keeps running during rollout.
