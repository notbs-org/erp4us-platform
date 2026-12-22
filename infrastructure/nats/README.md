# NATS operations

`compose.yaml` runs one pinned NATS broker with JetStream, configured
by [`../compose/article-nats.conf`](../compose/article-nats.conf). It has
per-service password identities, subject ACLs, a private network and the
`jetstream-data` volume; no port is published to the host and the HTTP monitor
binds container loopback only. JetStream file storage is capped at 96 MB.

`delivery-init` (`article-delivery init`) waits for JetStream health, creates
missing streams and durables, and refuses drift in subject, retention or ack
policy. Business event, business command, config event and critical
diagnostic streams expire after 30, 7, 14 and 2 days, with byte caps and
discard-new. Heartbeats and queries are not stored.

One installation can serve several companies. The tenant is the scope token of
every business subject (`v1.business.<tenant>.<domain>.event...`); each relay
reads the outbox of every tenant and publishes each event on its own tenant's
subject, and its NATS identity may publish only its own event types, for any
tenant (`v1.business.*.`). Durables filter with a wildcard at the tenant token;
provisioning widens an existing single-tenant durable in place, keeping its
position. A durable is shared by all tenants, so a message being retried delays
the others until it is acknowledged or quarantined.

## Production notes

- Use a TLS `NATS_URL` with a verified server name and mount
  `NATS_CREDENTIALS_FILE` (JWT/NKey) from a secret store; `NATS_CA_FILE` adds a
  private root CA.
- Provision streams and grants with a separate operator identity; back up
  JetStream together with MongoDB (receipt/inbox state must match the broker).
- `article-replay` reads the whole stream: treat it as a privileged operator
  role. Relay identities are trusted for every tenant of the installation, but
  only for their own event types; where companies need stronger isolation, use
  per-tenant grants or separate accounts.

## Relay heartbeat

With the stack running, read and change the heartbeat setting:

```sh
nabsctl compose -- --profile operator run --rm --no-deps article-config-reader
nabsctl compose -- run --rm --no-deps article-relay set-heartbeat 0 30
```

The first argument is the expected revision (use the one returned by the
reader); a stale revision fails. Seconds are `0` (off) or `1`–`3600`. Revision
zero falls back to the relay default of 15 seconds. The setting lives
in MongoDB, so include it in MongoDB backups.

## Replay and recovery

- Replay a retry-exhausted Article event with
  `article-replay replay <sequence>` (Compose profile `operator`) before
  stream retention expires. Never run overlapping replays.
- Before changing relay or broker versions: back up MongoDB and JetStream
  together, stop the relay, let `article-receipts` drain, and never run old and
  new relays at the same time. To roll back, drain the new outbox and receipts
  first; do not unset `publishedAt` or discard either stream.
