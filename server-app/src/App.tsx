import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import "./App.css";

type Direction = "miyoo" | "laptop" | "none";
type GamePlan = [string, boolean][];

interface SavedGame {
  name: string;
  fileId?: string;
  dataPath: string;
}

interface Game extends SavedGame {
  key: string;
  fileId: string;
  editFileId: boolean;
  direction: Direction;
  savedIndex: number;
}

interface TailscaleStatus {
  checked: boolean;
  running: boolean;
  address: string | null;
  error: string | null;
}

interface AddGameDialogProps {
  existingIds: string[];
  onAdd: (game: SavedGame & { fileId: string }) => Promise<void>;
  onClose: () => void;
}

function AddGameDialog({ existingIds, onAdd, onClose }: AddGameDialogProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [name, setName] = useState("");
  const [fileId, setFileId] = useState("");
  const [dataPath, setDataPath] = useState("");
  const [error, setError] = useState("");
  const [choosing, setChoosing] = useState(false);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  async function choosePath(directory: boolean) {
    setChoosing(true);
    setError("");
    try {
      const selected = await open({ directory, multiple: false });
      if (selected !== null) setDataPath(selected);
    } catch (e) {
      setError(`Could not open the path picker: ${e}. You can also enter a path manually.`);
    } finally {
      setChoosing(false);
    }
  }

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const trimmedName = name.trim();
    const trimmedId = fileId.trim();
    if (!trimmedName || !trimmedId || !dataPath.trim()) {
      setError("Enter a game name, file ID, and path.");
      return;
    }
    if (existingIds.includes(trimmedId)) {
      setError("File IDs must be unique.");
      return;
    }
    setSaving(true);
    setError("");
    try {
      await onAdd({ name: trimmedName, fileId: trimmedId, dataPath });
    } catch (e) {
      setError(`Could not save game: ${e}`);
    } finally {
      setSaving(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="game-dialog"
      aria-labelledby="add-game-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!saving) onClose();
      }}
    >
      <form onSubmit={submit}>
        <h2 id="add-game-title">Add New Game</h2>
        <label htmlFor="game-name">Game name</label>
        <input id="game-name" value={name} onChange={(e) => setName(e.target.value)} autoFocus required disabled={saving} />
        <label htmlFor="game-file-id">File ID</label>
        <input id="game-file-id" value={fileId} onChange={(e) => setFileId(e.target.value)} required disabled={saving} />
        <label htmlFor="game-path">File or folder path</label>
        <input id="game-path" value={dataPath} onChange={(e) => setDataPath(e.target.value)} required disabled={saving} />
        <div className="path-actions">
          <button type="button" onClick={() => choosePath(false)} disabled={choosing || saving}>Choose file</button>
          <button type="button" onClick={() => choosePath(true)} disabled={choosing || saving}>Choose folder</button>
        </div>
        {error && <p className="error" role="alert">{error}</p>}
        <div className="dialog-actions">
          <button type="button" onClick={onClose} disabled={saving}>Cancel</button>
          <button type="submit" className="primary" disabled={choosing || saving}>{saving ? "Saving..." : "Add game"}</button>
        </div>
      </form>
    </dialog>
  );
}

function App() {
  const [busy, setBusy] = useState(false);
  const [connected, setConnected] = useState(false);
  const [connectionError, setConnectionError] = useState("");
  const [status, setStatus] = useState("");
  const [games, setGames] = useState<Game[]>([]);
  const [loadingGames, setLoadingGames] = useState(true);
  const [gamesAvailable, setGamesAvailable] = useState(false);
  const [showAddGame, setShowAddGame] = useState(false);
  const [savingId, setSavingId] = useState<string | null>(null);
  const [startingTailscale, setStartingTailscale] = useState(false);
  const [tailscale, setTailscale] = useState<TailscaleStatus>({
    checked: false,
    running: false,
    address: null,
    error: null,
  });

  useEffect(() => {
    let active = true;
    invoke<SavedGame[]>("load_games")
      .then((saved) => {
        if (!Array.isArray(saved) || saved.some(
          (game) => !game || typeof game.name !== "string" || typeof game.dataPath !== "string" ||
            (game.fileId !== undefined && typeof game.fileId !== "string"),
        )) {
          throw new Error("Invalid saved game data");
        }
        if (active) {
          setGames(saved.map((game, index) => ({
            ...game,
            key: `saved-${index}`,
            fileId: game.fileId ?? "",
            editFileId: !game.fileId,
            direction: "none",
            savedIndex: index,
          })));
          setGamesAvailable(true);
        }
      })
      .catch((e) => {
        if (active) setStatus(`Failed to load games: ${e}`);
      })
      .finally(() => {
        if (active) setLoadingGames(false);
      });
    return () => { active = false; };
  }, []);

  useEffect(() => {
    let active = true;
    let receivedEvent = false;
    let receivedServerError = false;
    let unlisten: UnlistenFn | undefined;
    let unlistenError: UnlistenFn | undefined;

    async function watchConnection() {
      try {
        const stop = await listen<boolean>("syncer://connection-status", (event) => {
          if (!active) return;
          receivedEvent = true;
          if (typeof event.payload !== "boolean") {
            setConnected(false);
            setConnectionError("Received an invalid connection status.");
            return;
          }
          setConnected(event.payload);
        });
        if (!active) {
          stop();
          return;
        }
        unlisten = stop;
        const stopError = await listen<string | null>("syncer://server-error", (event) => {
          if (active) {
            receivedServerError = true;
            setConnectionError(event.payload ?? "");
          }
        });
        if (!active) {
          stopError();
          return;
        }
        unlistenError = stopError;
        try {
          const current = await invoke<boolean>("client_connection_status");
          if (active && !receivedEvent) {
            if (typeof current !== "boolean") throw new Error("Invalid connection status");
            setConnected(current);
          }
        } catch (e) {
          if (active && !receivedEvent && !receivedServerError) setConnectionError(`Connection status unavailable: ${e}`);
        }
      } catch (e) {
        if (active) setConnectionError(`Could not listen for connections: ${e}`);
      }
    }

    void watchConnection();
    return () => {
      active = false;
      unlisten?.();
      unlistenError?.();
    };
  }, []);

  useEffect(() => {
    let active = true;
    let receivedEvent = false;
    let unlisten: UnlistenFn | undefined;
    async function watchTailscale() {
      try {
        const stop = await listen<TailscaleStatus>("syncer://tailscale-status", (event) => {
          if (active) {
            receivedEvent = true;
            setTailscale(event.payload);
          }
        });
        if (!active) {
          stop();
          return;
        }
        unlisten = stop;
        const current = await invoke<TailscaleStatus>("tailscale_status");
        if (active && !receivedEvent) setTailscale(current);
      } catch (e) {
        if (active && !receivedEvent) {
          setTailscale({ checked: true, running: false, address: null, error: `Could not check Tailscale: ${e}` });
        }
      }
    }
    void watchTailscale();
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  async function addGame(game: SavedGame & { fileId: string }) {
    const saved = await invoke<SavedGame & { fileId: string }>("add_game", { game });
    setGames((current) => [...current, {
      ...saved,
      key: `saved-${current.length}`,
      savedIndex: current.length,
      editFileId: false,
      direction: "none",
    }]);
    setShowAddGame(false);
    setStatus("Game saved.");
  }

  function updateGame(key: string, changes: Partial<Pick<Game, "direction" | "fileId">>) {
    setGames((current) => current.map((game) => game.key === key ? { ...game, ...changes } : game));
  }

  async function saveFileId(game: Game) {
    const fileId = game.fileId.trim();
    if (!fileId || games.some((other) => other.key !== game.key && other.fileId.trim() === fileId)) {
      setStatus("File IDs must be nonempty and unique.");
      return;
    }
    setSavingId(game.key);
    try {
      const saved = await invoke<SavedGame & { fileId: string }>("set_game_file_id", {
        index: game.savedIndex,
        name: game.name,
        dataPath: game.dataPath,
        fileId,
      });
      setGames((current) => current.map((item) =>
        item.key === game.key ? { ...item, fileId: saved.fileId, editFileId: false } : item,
      ));
      setStatus("File ID saved.");
    } catch (e) {
      setStatus(`Failed to save file ID: ${e}`);
    } finally {
      setSavingId(null);
    }
  }

  async function startTailscale() {
    setStartingTailscale(true);
    setStatus("Starting Tailscale...");
    try {
      await invoke("start_tailscale");
      setStatus("Tailscale start requested. Waiting for its status...");
    } catch (e) {
      setStatus(`Failed to start Tailscale: ${e}`);
    } finally {
      setStartingTailscale(false);
    }
  }

  async function sync() {
    const selected = games.filter((game) => game.direction !== "none");
    if (selected.some((game) => game.editFileId)) {
      setStatus("Save the file ID for each selected game before syncing.");
      return;
    }
    const ids = selected.map((game) => game.fileId.trim());
    if (ids.some((id) => !id) || new Set(ids).size !== ids.length) {
      setStatus("Every selected game needs a unique file ID.");
      return;
    }
    const gamePlan: GamePlan = selected.map((game) => [
      game.fileId.trim(),
      game.direction === "laptop",
    ]);
    const selectedGames = selected.map(({ name, fileId, dataPath }) => ({
      name,
      fileId: fileId.trim(),
      dataPath,
    }));
    setBusy(true);
    setStatus("Waiting for client selections and syncing...");
    try {
      const result = await invoke<string>("submit_game_plan", { gamePlan, games: selectedGames });
      setStatus(result);
    } catch (e) {
      setStatus(`Sync failed: ${e}`);
    } finally {
      setBusy(false);
    }
  }

  return (
    <main className="container">
      <header className="page-header">
        <div>
          <h1>Syncer Server</h1>
          <p>Choose what to sync with your Miyoo.</p>
        </div>
        <div className="connection-panel">
          <div className="connection">
            <span className={`connection-dot ${tailscale.running ? "connected" : ""}`} aria-hidden="true" />
            {!tailscale.checked ? "Checking Tailscale..." : tailscale.running ? `Tailscale connected (${tailscale.address})` : "Tailscale disconnected"}
          </div>
          {tailscale.error && <p className="error">{tailscale.error}</p>}
          {tailscale.checked && !tailscale.running && (
            <button type="button" onClick={startTailscale} disabled={startingTailscale}>
              {startingTailscale ? "Starting Tailscale..." : "Start Tailscale"}
            </button>
          )}
          <div className="connection">
            <span className={`connection-dot ${connected && tailscale.running ? "connected" : ""}`} aria-hidden="true" />
            {connectionError ? "Connection unavailable" : connected && tailscale.running ? "Miyoo connected" : "Waiting for Miyoo"}
          </div>
        </div>
      </header>

      <section className="games-section" aria-labelledby="games-title">
        <div className="section-header">
          <div>
            <h2 id="games-title">Games</h2>
            <p>Choose an action for each game. Selections reset after restarting.</p>
          </div>
          <button type="button" onClick={() => setShowAddGame(true)} disabled={loadingGames || !gamesAvailable}>
            Add New Game
          </button>
        </div>

        {loadingGames ? <p>Loading games...</p> : games.length === 0 ? (
          <p className="empty-state">No games available. Add a game to get started.</p>
        ) : (
          <ul className="game-list">
            {games.map((game) => (
              <li key={game.key} className="game">
                <div className="game-details">
                  <strong>{game.name}</strong>
                  {game.editFileId ? (
                    <div className="missing-id">
                      <label htmlFor={`file-id-${game.key}`}>File ID</label>
                      <input
                        id={`file-id-${game.key}`}
                        value={game.fileId}
                        onChange={(e) => updateGame(game.key, { fileId: e.target.value })}
                        disabled={savingId === game.key}
                      />
                      <button type="button" onClick={() => saveFileId(game)} disabled={savingId !== null || busy}>
                        {savingId === game.key ? "Saving..." : "Save ID"}
                      </button>
                    </div>
                  ) : (
                    <span className="file-id">File ID: {game.fileId}</span>
                  )}
                  <span className="game-path">{game.dataPath}</span>
                </div>
                <fieldset className="directions" disabled={busy}>
                  <legend>Action for {game.name}</legend>
                  {([
                    ["miyoo", "Send to Miyoo"],
                    ["laptop", "Send to Laptop"],
                    ["none", "Do Nothing"],
                  ] as const).map(([value, label]) => (
                    <label key={value}>
                      <input
                        type="radio"
                        name={`direction-${game.key}`}
                        value={value}
                        checked={game.direction === value}
                        onChange={() => updateGame(game.key, { direction: value })}
                      />
                      {label}
                    </label>
                  ))}
                </fieldset>
              </li>
            ))}
          </ul>
        )}
      </section>

      <footer className="footer">
        <div aria-live="polite">
          {connectionError && <p className="error">{connectionError}</p>}
          {status && <p>{status}</p>}
        </div>
        <button type="button" className="primary sync-button" onClick={sync} disabled={!connected || !tailscale.running || busy || loadingGames || savingId !== null}>
          {busy ? "Syncing..." : "Sync"}
        </button>
      </footer>

      {showAddGame && (
        <AddGameDialog
          existingIds={games.map((game) => game.fileId.trim())}
          onAdd={addGame}
          onClose={() => setShowAddGame(false)}
        />
      )}
    </main>
  );
}

export default App;
