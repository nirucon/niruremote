# Security policy

NIRUREMOTE is a remote-access tool. Read [docs/SECURITY.md](docs/SECURITY.md)
before enabling it on a shared or multi-user machine.

- `connect` runs `niruremote serve --stdio` (protocol v2) on the
  authenticated SSH channel, or x11vnc in `-inetd` mode for a 0.2 host: no
  port is opened on the host or the client. `enable` (manual tunnels) is a
  loopback-only listener with a per-enable password. Never expose it directly.
- Everything runs as the logged-in user, never root. Saved RDP/VNC passwords
  live only in the login keyring and never in a command line, file or log.
- The clipboard is shared only while the viewer has focus, and content marked
  by a password manager is never shared.
- SSH host keys must be verified. NIRUREMOTE never accepts a new host key
  automatically.
- A locked screen stays locked; NIRUREMOTE never unlocks or bypasses it.
- See [docs/REVIEW-0.2.md](docs/REVIEW-0.2.md) for the 0.2 security review.
- Keep private hostnames, IPs, fingerprints and logs out of public issues.

Report security issues privately to the repository owner rather than opening a
public issue with host details.
