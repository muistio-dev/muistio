---
name: api-error-shape
description: "API errors return {error, code}; code is a stable English identifier"
metadata:
  type: reference
---

Clients switch on `code`, never on the message text. Example: `{"error": "Route not found", "code": "ROUTE_NOT_FOUND"}`.
