---
name: secrets-not-in-repo
description: "Never commit API keys or .env files; secrets live in the vault"
metadata:
  type: feedback
---

The pre-commit hook scans for keys, but it is a safety net, not the rule.
