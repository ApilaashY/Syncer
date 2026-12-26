# Syncer

Syncer is a prototype for synchronizing an emulator save between a laptop and a
Miyoo Mini+ over Tailscale. It has a Rust client for the handheld and a Tauri
desktop server with a React/TypeScript interface.

**Back up your saves before trying it.** The workflow has not been verified
end-to-end on a Miyoo Mini+.

## Project layout

- [`client-app/`](client-app/): client sources and tests, built with the root
  Cargo project.
  - [`src/client.rs`](client-app/src/client.rs): OnionOS configuration and framebuffer UI.
  - [`src/connection.rs`](client-app/src/connection.rs): client connection and
    game-plan handling.
  - [`src/client_text.rs`](client-app/src/client_text.rs): command-line client for
    testing from a computer without a handheld.
  - [`src/picker.rs`](client-app/src/picker.rs): file picker for new games.
  - [`src/screen.rs`](client-app/src/screen.rs) and
    [`src/input.rs`](client-app/src/input.rs): handheld screen and buttons.
- [`src/transfer.rs`](src/transfer.rs): shared file and folder transfer protocol.
- [`src/protocol.rs`](src/protocol.rs): messages used to agree on a sync and confirm it.
- [`src/session.rs`](src/session.rs): transfer loop and keep-alive signals shared by
  both devices.
- [`src/command.rs`](src/command.rs): runs Tailscale commands with a time limit.
- [`server-app/`](server-app/): Tauri desktop application.
  - [`src/App.tsx`](server-app/src/App.tsx): React interface and saved games list.
  - [`src-tauri/src/lib.rs`](server-app/src-tauri/src/lib.rs): Tauri commands
    and game storage.
  - [`src-tauri/src/network.rs`](server-app/src-tauri/src/network.rs): Tailscale
    status, connection management, and transfer orchestration.

## Requirements

- A laptop with Rust/Cargo, Node.js and npm, plus the
  [Tauri v2 platform prerequisites](https://v2.tauri.app/start/prerequisites/).
- Tailscale installed and authenticated on both devices, with each device able
  to reach the other on the same tailnet. The handheld client runs
  `tailscale up` and `tailscale down`; the desktop server checks status and
  changes it only when **Start Tailscale** is clicked. On macOS that button
  opens the Tailscale app if its service is unavailable. On other systems,
  start the Tailscale service separately. The text client does not run
  Tailscale commands.
- A way to build and run a Rust executable compatible with the Miyoo's actual
  CPU, operating system, ABI, and libraries. See
  [Build for the handheld](#build-for-the-handheld). A desktop build cannot
  simply be copied to the handheld.
- Network/firewall and Tailscale access rules that allow the client to reach
  TCP port `7878` on the laptop.

The client writes a basic status log to `/dev/fb0` when available and to
standard output. Framebuffer layout, permissions, the launcher, and Tailscale
installation on the handheld may require device-specific setup; they are not
provided here.

## Configure the client

Create `/mnt/SDCARD/App/Syncer/syncer.conf` on the handheld, or put
`syncer.conf` in the client's working directory as a fallback. The first
readable file is used. For example:

```ini
# Laptop's Tailscale IPv4 address
TARGET=100.101.102.103
TAILSCALE=/path/to/tailscale
```

Replace the example paths and address for your devices.

| Key | Meaning |
| --- | --- |
| `TARGET` | Required server address. The client adds port `7878` if the value contains no colon. An IPv4 address with an explicit port, such as `100.101.102.103:7878`, is also accepted. |
| `TAILSCALE` | Optional path to the Tailscale executable. Defaults to `tailscale` on `PATH`. |

Use one `KEY=VALUE` per line. Blank lines and lines beginning with `#` are
ignored; inline comments are **not** stripped. Prefer absolute file paths,
especially when launching from the handheld's UI.

File IDs and paths use JSON configuration:

```json
{
  "tmp-store": "/path/to/temporary-directory",
  "saves": [
    { "file_id": "game-save", "store_url": "/path/to/game.sav" },
    { "file_id": "game-folder", "store_url": "/path/to/game-folder" }
  ]
}
```

A game that syncs multiple files uses `files` instead of `store_url`. The keys
are the labels set in the desktop app, and each file can have a different name
and folder on each device:

```json
{
  "file_id": "emerald",
  "files": {
    "srm": "/path/to/saves/Emerald.srm",
    "state.auto": "/path/to/states/Emerald.state.auto",
    "state.auto.png": "/path/to/states/Emerald.state.auto.png"
  }
}
```

`store_url` is the exact local file or folder path, not its parent. The same
IDs must be configured on the server. `tmp-store` is a directory used to
stage incoming data. Paths should be absolute; relative paths are resolved
against the client's working directory. The handheld reads
`/mnt/SDCARD/App/Syncer/config.json`; if it does not exist, the initial
configuration is taken from the embedded
[`client-app/src/config.json`](client-app/src/config.json). Accepted new IDs
are saved to the handheld's configuration file and do not require a rebuild.
When using the local `syncer.conf` fallback, the client uses `config.json` in
the same directory instead. Use a suitable handheld configuration and
temporary directory before syncing.

## Configure and run the desktop server

`TAILSCALE` can optionally specify the executable path if it is not on the
app's `PATH`.

From a terminal, for example on macOS or Linux:

```sh
cd server-app
npm ci
# Optional: export TAILSCALE="/absolute/path/to/tailscale"
npm run tauri dev
```

The desktop UI loads the existing game list from `games.json` in Tauri's
app-data directory (`com.syncer.server`; on macOS, typically
`~/Library/Application Support/com.syncer.server/games.json`). New games,
paths and file IDs are saved there; transfer selections reset on restart.
Existing games without IDs must be assigned one before syncing. **Delete** removes
a game from this list only. Its save files, backups, and the handheld's saved
locations are kept.

## Run a sync

1. Back up the saves and stop the emulator on both devices. Add the games and
   file IDs in the desktop app.
2. Launch the desktop app. If Tailscale is disconnected, click **Start
   Tailscale**. Once it is connected, the server listens on its Tailscale
   IPv4 address.
3. Launch the handheld client. Once the desktop app shows it connected, choose
   an action for each game and click **Sync**. For an unknown ID, the client
   asks whether to add it and where its local data belongs. Declined IDs are
   skipped; accepted IDs are saved for later.

To sync a save with its save states and screenshots, select **Multiple files**
when adding a game, or use **Edit files** on an existing one. Each file gets a
label. The client asks for its own path for each label once, suggesting names
that match the first file you choose. Listed files do not all need to exist on the
sending device, but at least one must. If only the receiving device has a file,
it is moved to that device's backup, so that an old save state is not loaded
over a newer save. The desktop app asks before doing this.

Before replacing data that has changed since the last sync, or that has never
been synced, the desktop app asks which games to replace. The rest are skipped.
Directions reset after each sync. Two games cannot use the same file or
overlapping folders.

### Restore a backup

Files are copied to a backup before they are replaced or removed. Each device
keeps the last 10 backups of each game:

- Laptop: `backups` next to `games.json` in the app-data directory.
- Miyoo and text client: `backups` next to the client's `config.json`.

Each game has a folder of numbered backups, where the highest number is the
newest. To restore one, close the emulator and copy its files back to the
`original` paths listed in `backup.json`.

To stop a sync, click **Cancel** in the desktop app. On the handheld, press B
while it is waiting for the laptop. If either device stops responding for 15
seconds, the other one gives up and reports it. The client keeps trying to
connect for 45 seconds, and gives Tailscale 60 seconds to start.

### Choose files on the handheld

When the laptop syncs a game that the handheld does not know, the handheld asks
where its data is. It searches `Saves/CurrentProfile` and lists files that look
like the same game first, even if the name differs, so usually you only need to
press A. For a game with several files, it then suggests the matching name and
folder for each of the others.

If the right file is not listed, choose **Browse the SD card**:

| Button | Action |
| --- | --- |
| Up / Down | Move; hold to scroll |
| A | Open a folder or choose a file |
| B | Go back one folder |
| Left / Right or L1 / R1 | Move a page |

To store a file that does not exist yet, open a folder and choose **Save here
as...**. Skipping a game asks again next time.

The picker and handheld deployment have not yet been tested on a device.

The handheld client runs `tailscale up` and `tailscale down`, which affects
that device's Tailscale connection even if it was already in use. The desktop
server never disconnects Tailscale. A forced exit or failed command can leave
the handheld connected.

To build the client for the current machine for development, from the
repository root:

```sh
cargo build --bin client
```

The resulting `target/debug/client` needs a client config and a compatible
server.

### Build for the handheld

Run [`build-miyoo.sh`](build-miyoo.sh) on macOS or Linux, or
[`build-miyoo.ps1`](build-miyoo.ps1) in PowerShell on Windows. Both need only Rust
installed with [rustup](https://rustup.rs), and add the Rust target if it is
missing:

```sh
./build-miyoo.sh
```

```powershell
powershell -ExecutionPolicy Bypass -File .\build-miyoo.ps1
```

The executable is written to
`target/armv7-unknown-linux-musleabihf/release/client`. It includes the libraries
it needs, so it does not depend on the versions installed on the handheld, and no
separate cross-compiler is required. Copy it and the config to the handheld.

### Test with the text client

The text client uses the same connection and transfer code as the handheld
client, but does not run `tailscale up` or `tailscale down`. Start a compatible
server first and make sure its address is reachable. If using a Tailscale
address, connect Tailscale separately on the computer running the text client.
The text client reads [`client-app/src/config.json`](client-app/src/config.json)
at runtime, including its `target-ip` field, and saves accepted mappings there.
Set `SYNCER_CONFIG` to use another JSON file. From the repository root:

```sh
cargo run --bin client-text
```

Set `target-ip` to the server's address; the port defaults to `7878` when
omitted. For an unknown ID, answer the terminal prompt and enter the exact
local path. The text client does not read `syncer.conf`.

## How synchronization works

Both sides exchange length-prefixed JSON messages:

1. The server sends a versioned plan with each ID, direction, and available file
   or folder metadata.
2. The client resolves or prompts for each ID, then replies for each item with
   whether it can sync it, a reason if not, and a fingerprint of its data. A
   problem with one game does not stop the others.
3. The server compares both fingerprints with those from the last sync, asks the
   user about any conflicts, and sends the final decision.
4. The approved items transfer in order. After each one, the receiver confirms
   that it is stored, or reports why it could not be.
5. The server confirms that it has seen every result. Only then does the client
   disconnect and stop Tailscale.

Whenever one side is waiting, the other sends a keep-alive message every four
seconds, so a lost connection is noticed while the user is still choosing.

This changes the wire protocol: rebuild and update both the client and server
together. Older versions cannot sync with this version.

For each item, the sender writes a type byte (`0` for file, `1` for folder,
`2` for a set of files, `255` for a failure followed by its reason). A folder or
set is followed by a length-prefixed JSON array of relative paths or labels,
then each file in that order. Each file is a length-prefixed JSON object with
`name`, `chunks`, and `size` (bytes), then exactly `size` raw bytes, then their
32-byte SHA-256 hash. The chunk size is 4096 bytes; `chunks` is the ceiling of
size divided by 4096. Length prefixes are unsigned four-byte big-endian byte
counts; each JSON value is limited to 1 MiB. Empty folders are supported, but
empty subdirectories and symlinks are not transferred.

Both sides can use `syncer_client::transfer` from the root package. For example,
the Tauri Rust manifest can add:

```toml
syncer_client = { package = "syncer", path = "../.." }
```

The handheld stages incoming files in `tmp-store`; the desktop uses its
application cache directory. Every file in an item is received and verified
before anything is replaced. The old files are then backed up, and the new ones
are written to disk next to their destinations and renamed into place. If any
of them cannot be replaced, the others are put back. Losing power in the middle
of the renames can still leave some files updated, in which case the previous
versions are in the backup. Folder syncs keep files that were not sent.

## Current limitations and safety

- This is a prototype. The built-in backups are on the same device as the saves,
  so keep separate copies too.
- Close the emulator on both devices before syncing. An emulator that is still
  running can write its own copy over the synced save when it closes.
- A saved client path can only be changed by editing the client's `config.json`.
- The server listens only on its Tailscale IPv4 address, but the protocol
  itself has no authentication or encryption. Any peer permitted by your
  Tailscale access rules to reach port 7878 can connect; use a trusted tailnet
  and restrict access with Tailscale policy and a firewall.
- Tailscale must already be installed and usable. The framebuffer display and
  handheld deployment have not been verified on the target device.

## Development checks

```sh
# Client, from the repository root
cargo check --bin client
cargo test

# Desktop app frontend and Rust backend
cd server-app
npm ci
npm run build
cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml --lib
```
