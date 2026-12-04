---
title: Retrying failed calls
type: topic
tags: [reliability]
created: 2026-03-02
updated: 2026-03-02
---

# Retrying failed calls

Verified in the field: a retry of a failed idempotent request should use exponential backoff with jitter, and the
wait should be capped at 30 seconds. New finding: honour a server `Retry-After` header when present, ahead of the
computed delay.
