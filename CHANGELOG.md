# Changelog


## v0.1.0 (2026-12-25)

### Features
- Run declared actions on other machines, once per key
- Https through a proxy without a second crypto library; bench that cuts the link

### Fixes
- Wait for a missing address and keep disk syncs out of reads
- Name the MCP server farhand
- Refuse nonces over 64 bytes

### Other
- Check that stopped children are gone, not that time passed
- Measured result of the cut-link bench; a failed bench now fails its job


