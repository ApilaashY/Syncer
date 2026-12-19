# Syncer desktop server

See the [project README](../README.md) for setup, usage, architecture, and
current limitations.

## Connections and storage

The server checks Tailscale status without changing it. If disconnected, use
**Start Tailscale** to connect; on macOS, the button also opens the Tailscale
app when its service is unavailable. The server does not disconnect Tailscale
on exit. Starting Tailscale preserves its existing preferences and times out
after 20 seconds if the CLI does not finish. Set the `TAILSCALE` environment
variable before launching Syncer if the CLI is not on its `PATH`. Tailscale
must be installed and authenticated.

The listener binds to the laptop's Tailscale IPv4 address on port 7878. It
accepts one client at a time and shows the connection in the UI. File IDs and
paths are saved in the application's `games.json`; older games without IDs
must be assigned one before syncing.

The Sync button submits `[fileId, clientSends]` pairs, excluding Do Nothing.
`true` sends to the laptop and `false` sends to the Miyoo. Incoming files are
staged under the application cache directory before being installed. See the
project README for protocol and safety limitations. The client can add unknown
IDs or skip them before transfers start; update both devices to the same
protocol version.
