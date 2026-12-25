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
  - [`src/onion_picker.rs`](client-app/src/onion_picker.rs): OnionOS path picker.
- [`src/transfer.rs`](src/transfer.rs): shared file and folder transfer protocol.
- [`src/protocol.rs`](src/protocol.rs): game-plan negotiation protocol.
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
  CPU, operating system, ABI, and libraries. The repository sets a linker for
  one ARM target (see [Build for the handheld](#build-for-the-handheld)), but
  does not include a toolchain or deployment scripts. A desktop build cannot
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
Existing games without IDs must be assigned one before syncing.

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
that match the first file you choose. Listed files that do not exist on the
sending device are skipped and counted in the result, but at least one must
exist. Skipped files are left unchanged on the receiving device, so an old save
state can remain next to a newer save.

On OnionOS, the picker uses the system terminal and selection menu. Navigate
with the D-pad and A; START cancels. Choose an existing file or folder, or
for an incoming item choose the suggested name inside the current folder.
Existing destination data may be overwritten or merged after confirmation.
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

[`.cargo/config.toml`](.cargo/config.toml) sets `arm-linux-gnueabihf-gcc` as the
linker for the `armv7-unknown-linux-gnueabihf` target. Install that
cross-compiler and make sure it is on your `PATH`, then run from the repository
root:

```sh
rustup target add armv7-unknown-linux-gnueabihf
cargo build --release --bin client --target armv7-unknown-linux-gnueabihf
```

The executable is written to
`target/armv7-unknown-linux-gnueabihf/release/client`. The toolchain's glibc
must be compatible with the version on the handheld. Deploy the executable and
config using your device's normal app installation method.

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

The server sends a versioned, length-prefixed JSON game plan with each ID,
direction, and available file or folder metadata. The client resolves or
prompts for each ID, then sends a length-prefixed acceptance list. Both sides
skip declined items and transfer the remaining items in order. The server
waits for the user's response before starting transfers. Client-only IDs are
not advertised to the desktop.

This changes the wire protocol: rebuild and update both the client and server
together. Older versions cannot sync with this version.

For each item, the sender writes a type byte (`0` for file, `1` for folder,
`2` for a set of files). A set is followed by a length-prefixed JSON array of
the labels being sent, then each file in that order. The receiver stores each
one at its own path for that label.
A folder is followed by a length-prefixed JSON array of relative file paths,
then each file in that order. Each file starts with a length-prefixed JSON
object with `name`, `chunks`, and `size` (bytes), followed by exactly `size`
raw bytes. The chunk size is 4096 bytes; `chunks` is the ceiling of size
divided by 4096. Length prefixes are unsigned four-byte big-endian byte counts;
each JSON header is limited to 1 MiB. Empty folders are supported, but empty
subdirectories and symlinks are not transferred.

Both sides can use `syncer_client::transfer` from the root package. For example,
the Tauri Rust manifest can add:

```toml
syncer_client = { package = "syncer", path = "../.." }
```

The handheld stages incoming files in `tmp-store`; the desktop uses its
application cache directory. A folder or set of files is fully received before
any of its files are installed; files that were not sent remain untouched. Each completed file is copied to a temporary
location next to its destination and renamed into place, allowing `tmp-store`
to be on a different filesystem. A failure during the merge can leave some
files updated, so replacing a folder or set as a whole is not atomic.
The transfer protocol does not currently acknowledge successful installation
to the sender.

## Current limitations and safety

- This is a prototype, not a backup system. There is no conflict resolution,
  version history, resume, or post-transfer hash
  verification. A success message does not guarantee both ends verified the
  saved file. Keep separate backups.
- Syncing in the wrong direction can overwrite a newer save. The app does not
  compare timestamps or make a backup before replacing files.
- If a saved ID on the client points to a missing file that it should send, or
  to the wrong type (file or folder), the whole sync fails before any transfer
  starts. Fix the path in the client's `config.json`, or choose **Do Nothing**
  for that game.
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
