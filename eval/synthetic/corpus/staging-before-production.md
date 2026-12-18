---
name: staging-before-production
description: "Deploy to staging first; production only after the smoke tests pass on staging"
metadata:
  type: feedback
---

Staging mirrors production data shape. Run `make smoke` against staging before promoting the build.
