# Security policy

## Reporting a vulnerability

Use GitHub's private reporting: **[Report a vulnerability](https://github.com/Egoushka/farhand/security/advisories/new)** (Security tab → Report a vulnerability). Please do not open a public issue or discussion for it.

Include what you found, how to reproduce it, and the version (`farhand --version`). You will get a reply, and a fix or a clear "not a vulnerability" with the reason, as fast as one person can; a confirmed issue is fixed in a release and credited in its notes unless you prefer otherwise.

## Supported versions

The latest release gets security fixes. Older releases do not; upgrade first (see [UPGRADING.md](../UPGRADING.md)).

## What the diagnostics report contains

`farhand doctor` prints versions, your OS, which settings are present (names only, never values) and the result of each check. Home paths, tokens, keys, passwords, private addresses and host names are masked before anything is printed, and nothing is sent anywhere.
