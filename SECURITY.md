# Security policy

Velora is an experimental remote-control application. A connected peer may see private screen content, hear audio and control the host. No version currently has a security maintenance guarantee. Reports against the current main branch and alpha are welcome.

## Report privately

Use [GitHub private vulnerability reporting](https://github.com/Pokemonji/Velora/security/advisories/new) if enabled. If unavailable, request a private contact channel from the maintainer in an issue without disclosing the vulnerability. Wait for a private channel before sharing details.

Include the affected commit, platforms, transport, required access, observed impact and minimal reproduction on your own devices. Redact keys, IP addresses, device names, personal content and tokens. Do not attach live credentials or full packet captures. Coordinate disclosure with the maintainer.

## Reduce exposure

- Use a non-sensitive test desktop, a restricted tailnet and trusted devices. Limit peer access with tailnet policy. Do not expose ports to the internet.
- Keep input and audio disabled unless required. Verify the receiver before pairing. Treat diagnostic binaries as separate, unaudited tools.
- If a key or device is compromised, stop streaming, remove the peer from the tailnet, forget saved credentials and generate a fresh pairing key before reconnecting. Removing a local key alone cannot invalidate a copied key.
- Review driver sources and keep Windows, Android and VPN clients patched. Build from reviewed source. This alpha offers no validated signed binaries.

Priority review areas include peer binding, replay resistance, reconnect behavior, input authorization, malformed media handling and key lifecycle. VPN transport and local key protection alone do not prove end-to-end application security.
