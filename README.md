# farhand

farhand runs declared actions on other machines. Each job runs once per key, and its typed result survives a dropped connection.

## Problem

An agent that uses ssh gets a shell and a stream of text. If the connection drops, it cannot tell whether the command ran, so it has to guess: repeat it, or give up. The key that let it in also lets it run anything.

| | ssh | farhand |
|---|---|---|
| What can run | any command | the actions the machine declares |
| Result | text and an exit code | typed output and a state |
| Connection drops | outcome not known | repeat the call with the same key; it returns the same job |
| Access | a key for the machine | a key or a grant for named actions, for a limited time |

## Measured

[bench/cut_link.py](bench/cut_link.py) runs a 0.4 s job 40 times per caller and cuts the first connection of each trial after a random 0 to 0.8 s.

| Caller | ran twice | wrong answer | never ran | time |
|---|---|---|---|---|
| ssh, once | 0 | 21 | 8 | 12.4 s |
| ssh, repeated until it returns 0 | 21 | 0 | 0 | 27.6 s |
| farhand | 0 | 0 | 0 | 24.5 s |

GitHub's Ubuntu 26.04 runner, commit `f6b2dc4`, 2026-12-25. "Wrong answer": the caller's last word on whether the job ran does not match what happened.

## Install

Download a release binary, or build it:

```sh
cargo install --git https://github.com/Egoushka/farhand
```

## Quick start

```sh
farhand init laptop        # makes a key and ~/.config/farhand
farhand serve &
farhand discover
farhand call laptop uptime
```

## Declare an action

One file is one action. `~/.config/farhand/actions/disk-free.toml` counts from the next call, with no restart:

```toml
description = "Free space of one mounted volume"
command = ["df", "-Pk", "{path}"]
retry_safe = true

[input.path]
type = "string"
pattern = "/[A-Za-z0-9/_.-]*"
```

- No shell reads the command. One input stays one argument, and a value that starts with `-` is refused.
- Write a literal brace as `{{` or `}}`.
- `check` is a command that answers "did it take effect?" after a crash: exit 0 yes, exit 1 no.
- `output.format = "json"` with `output.fields` refuses output of another shape.
- `env` lists the environment variables the command may see.

`farhand doctor` checks every file and the way to every machine.

## Connect a second machine

Run `farhand init` on both. Then:

1. On the machine that runs actions, set `listen` in `farhand.toml` to a private address and add the caller. An address that is not up yet, such as a VPN's, is waited for:

   ```toml
   [[caller]]
   name = "laptop"
   key = "<farhand id on the laptop>"
   actions = ["disk-*"]
   ```

2. On the caller, add the machine to `client.toml`:

   ```toml
   [machine.server]
   urls = ["http://10.0.0.2:7433"]
   key = "<farhand id on the server>"
   ```

To let a third key in for one task: `farhand grant <key> --machine server --action 'disk-*' --task cleanup --minutes 30`. Save the output in the holder's `grants/` folder.

## Use it from an agent

farhand is an MCP server with six tools: discover, describe, call, watch, result, cancel.

```json
{"mcpServers": {"farhand": {"command": "farhand", "args": ["mcp"]}}}
```

Other programs can use the CLI, which prints JSON, or [the HTTP protocol](docs/protocol.md).

## Reach a machine without the daemon

Declare an action whose command is ssh. ssh exits with 255 when the link fails, which says nothing about the remote command:

```toml
description = "Restart the media server on the NAS"
command = ["ssh", "nas", "systemctl restart media"]
retry_safe = true
unknown_exit = [255]
```

## Run it as a service

Each job runs in its own process and outlives a restart of the daemon, so the service manager must not kill the whole group. systemd: `KillMode=process`. launchd: `AbandonProcessGroup`. Examples are in [examples/](examples/).

## Limits

- Calls are signed, not encrypted. Keep the port on a private network or behind TLS.
- "Once" holds as far as the machine can know. When a crash leaves the outcome open and the action has no check, the state is `unknown`.
- Linux and macOS.

## Licence

MIT
