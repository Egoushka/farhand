# farhand protocol, version 1

A caller asks a machine to run an action the machine declared. The machine keeps a log of jobs, so the answer survives a lost connection.

## Transport

Each call is `POST /v1/<op>` with a JSON body over HTTP/1.1. Calls are signed, not encrypted: use a private network (Tailscale, WireGuard), an SSH tunnel, or a reverse proxy with TLS.

Every machine and caller has an Ed25519 key. Public keys and signatures are base64url without padding.

| Request header | Value |
|---|---|
| `farhand-key` | the caller's public key |
| `farhand-time` | Unix seconds; at most 60 s away from the machine's clock |
| `farhand-nonce` | a fresh random string of at most 64 bytes; a repeated one is refused |
| `farhand-sig` | signature of the text below |

```
farhand/1 request\n<machine>\n<op>\n<time>\n<nonce>\n<sha256 of the body, hex>
```

The reply carries `farhand-sig`, made with the machine's key. A caller must drop a reply whose signature does not match.

```
farhand/1 reply\n<machine>\n<nonce of the request>\n<HTTP status>\n<sha256 of the body, hex>
```

## Calls

| Op | Body | Reply |
|---|---|---|
| `discover` | `query`, `grants` | `machine`, `actions`: name, description, `retry_safe`. Only what the caller may call |
| `describe` | `action`, `grants` | inputs, output, `timeout_seconds`, `retry_safe`, `has_check` |
| `call` | `action`, `key`, `inputs`, `task`, `grants` | `job`, `new` |
| `watch` | `id` or `key`, `since`, `wait_seconds` (at most 25) | `job`, when it is final, when `rev` passes `since`, or when the wait ends |
| `result` | `id` or `key` | `job` |
| `cancel` | `id` or `key` | `job` |

A caller sees its own jobs only.

## The key

The caller picks `key` before it sends `call`. The machine stores it with the job before anything runs. A second `call` with the same key returns the first job, with `new: false`. With another action or other inputs it is refused with `key_conflict`. So after a lost reply, send the same call again.

Keys are remembered for `keep_days` after the job ends (30 by default). After that the same key starts a new job.

## Job states

| State | Final | Meaning |
|---|---|---|
| `accepted` | no | in the log, not started |
| `running` | no | started |
| `settling` | no | cut off; the machine is finding out what happened |
| `succeeded` | yes | exit 0 and the output fits its declaration, or the check says it took effect |
| `failed` | yes | ran and failed, or the check says it did not take effect |
| `timed_out`, `cancelled` | yes | stopped; it may have taken effect in part |
| `unknown` | yes | cut off, and nothing can tell whether it took effect |

A job is cut off when its runner dies, or when the command ends with a code listed in `unknown_exit`. The machine then waits until no process of the job is left, and:

1. runs `check`, if the action has one. Exit 0 means it took effect: `succeeded`.
2. otherwise, if the action is `retry_safe`, runs it again, up to 3 attempts in total.
3. otherwise, on check exit 1: `failed`. On anything else, or with no check: `unknown`.

## Grants

A grant lets another key call named actions for a limited time. It is `{"claims": "<JSON text>", "sig": "<signature>"}`, signed over `farhand/1 grant\n<claims>`. The claims are `id`, `issuer`, `holder`, `machine`, `actions`, `task`, `from`, `until`, `max_calls`.

The machine accepts it when the signature fits, the holder is the caller, the machine and time fit, the issuer's `may_grant` covers the action, and the id is not in `revoked_grants`.

## Errors

`{"error": {"kind", "message", "retry"}}`. `retry` is `same` (send it again as it is) or `change` (the request has to change first). Kinds: `bad_request`, `bad_input`, `unauthenticated`, `clock_skew`, `forbidden`, `not_found`, `key_conflict`, `busy`, `internal`.

## Limits

- If only the runner dies and the action lives on, nothing enforces the time limit or a cancel. The job stays `running` until the action ends.
- The check is as good as its author. A check that says "yes" too early gives a wrong `succeeded`.
- Inputs and output are stored in the job log. Pass a secret by the name of an environment variable (`env`), never as an input.
