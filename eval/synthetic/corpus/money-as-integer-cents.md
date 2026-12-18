---
name: money-as-integer-cents
description: "Money is stored as integer cents, never as floats"
metadata:
  type: feedback
---

Floats lost a cent on every hundredth invoice line. Use i64 cents and format at the edge.
