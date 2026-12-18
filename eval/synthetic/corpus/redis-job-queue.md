---
name: redis-job-queue
description: "Background jobs use a Redis queue; workers restart on every deploy"
metadata:
  type: reference
---

A job that runs longer than 10 minutes is killed and retried once.
