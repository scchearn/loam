---
title: Retry backoff policy
type: topic
tags: [reliability]
created: 2026-01-10
updated: 2026-01-10
---

# Retry backoff policy

Clients retry failed idempotent requests with exponential backoff and full jitter, capped at 30 seconds.
Non-idempotent requests are never retried automatically.
