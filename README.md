# callmemaybe

On call clone app - call me when we see an alert come in.

A small, single-binary pager. Grafana sends alerts to it as webhooks, and it
phones whoever is on call. The callee presses 1 to acknowledge; if nobody
acknowledges, it calls again and escalates through a configured chain.

```
Grafana ──webhook──▶ callmemaybe ──REST──▶ Twilio ──☎──▶ on-call engineer
                         ▲                                  │
                         └──── /callbacks (pressed 1) ◀─────┘
```

## How it works

- **Incidents.** One incident is opened per Grafana alert group (`groupKey`).
  Repeat `firing` notifications update it without paging again. A `resolved`
  notification closes it and stops any pending calls.
- **Schedule.** A rotation steps through `rotation.members` once per
  `shift_length`, starting at `rotation.start`. `overrides` replace the rotation
  for a time window.
- **Escalation.** Each step calls a target (`oncall`, `next` (the next person in
  rotation), or a person's name) `attempts` times, waiting `ack_timeout` after
  each call. After the last step, the whole chain runs again `repeat` more times,
  then paging stops.
- **Durability.** Incidents and escalation progress are stored in SQLite, so a
  restart picks up where it left off.
- **Providers.** Calling is done through the `VoiceProvider` trait
  ([src/provider/mod.rs](src/provider/mod.rs)). Two providers are included:
  `twilio`, and `log`, a dry run that places no calls.

## Configuration

See [config.example.yaml](config.example.yaml). Anywhere in the file, `${VAR}`
is replaced with the value of environment variable `VAR`; use this for
secrets. The config path comes from the first CLI argument, then
`$CALLMEMAYBE_CONFIG`, and defaults to `config.yaml`.

### Grafana

Create a **Webhook** contact point:

- URL: `https://<public_url>/webhook/grafana`
- Authorization header: scheme `Bearer`, credentials = `webhook_token`

Route the alerts that should page someone to that contact point. Grafana's
group-by setting controls what counts as one incident.

### Twilio

1. Buy a voice-capable number and put it in `provider.from_number`.
2. Set `account_sid` and `auth_token`.
3. `server.public_url` must be reachable from the internet at exactly that URL.
   Twilio signs the full callback URL, so a proxy that rewrites paths or hosts
   breaks the signature check.

## API

Requires `Authorization: Bearer <api_token>`. If `api_token` is unset or empty,
the API is disabled.

| Method | Path | |
|---|---|---|
| GET | `/api/oncall` | who is on call now, until when, and the backup |
| GET | `/api/incidents[?all=true]` | open incidents (or all) |
| GET | `/api/incidents/{id}` | incident plus its call attempts |
| POST | `/api/incidents` | `{"title": "...", "summary": "..."}`: page now (useful for testing) |
| POST | `/api/incidents/{id}/ack` | acknowledge (`{"by": "name"}` optional) |
| POST | `/api/incidents/{id}/resolve` | resolve |

`GET /healthz` is unauthenticated.

## Development

```sh
cargo test
cp config.example.yaml config.yaml   # set provider.type: log for a dry run
WEBHOOK_TOKEN=x API_TOKEN=y TWILIO_ACCOUNT_SID=x TWILIO_AUTH_TOKEN=x cargo run
```

## Deploying (Kubernetes)

```sh
docker build -t ghcr.io/<you>/callmemaybe:0.1.0 .
helm upgrade --install callmemaybe charts/callmemaybe -f my-values.yaml
```

Put the app config under `config:` in your values file. Secrets go in
`secret.values` or in an existing Secret (`secret.existingSecret`); its keys
become environment variables for `${VAR}` substitution. The Deployment is pinned
to one replica with the `Recreate` strategy because SQLite and the escalation
loop are single-instance.
