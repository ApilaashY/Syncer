import { useEffect, useRef, useState } from "react";
import type { FormEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import "./App.css";

type Direction = "miyoo" | "laptop" | "none";
type GamePlan = [string, boolean][];

interface GameFile {
  label: string;
  path: string;
}

interface GameSources {
  dataPath: string;
  files?: GameFile[];
}

interface SavedGame extends GameSources {
  name: string;
  fileId?: string;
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

interface GameDialogProps {
  game?: Game;
  existingIds: string[];
  onSave: (game: SavedGame & { fileId: string }) => Promise<void>;
  onClose: () => void;
}

interface FileRow extends GameFile {
  key: number;
}

interface Conflict {
  fileId: string;
  reasons: string[];
}

interface ConflictDialogProps {
  conflicts: Conflict[];
  games: Game[];
  onAnswer: (approved: string[]) => void;
}

function ConflictDialog({ conflicts, games, onAnswer }: ConflictDialogProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [approved, setApproved] = useState<string[]>([]);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  function toggle(fileId: string, checked: boolean) {
    setApproved((current) => checked ? [...current, fileId] : current.filter((id) => id !== fileId));
  }

  return (
    <dialog
      ref={dialogRef}
      className="game-dialog"
      aria-labelledby="conflict-title"
      onCancel={(event) => {
        event.preventDefault();
        onAnswer([]);
      }}
    >
      <h2 id="conflict-title">Replace newer data?</h2>
      <p className="hint">
        These games have data that this sync would replace. Select the ones to replace; the rest are skipped.
        Replaced files are kept in a backup.
      </p>
      <ul className="conflicts">
        {conflicts.map(({ fileId, reasons }) => {
          const game = games.find((item) => item.fileId.trim() === fileId);
          return (
            <li key={fileId}>
              <label>
                <input
                  type="checkbox"
                  checked={approved.includes(fileId)}
                  onChange={(e) => toggle(fileId, e.target.checked)}
                />
                {game?.name ?? fileId}: {game?.direction === "laptop" ? "Miyoo to laptop" : "laptop to Miyoo"}
              </label>
              {reasons.map((reason) => <p key={reason}>{reason}</p>)}
            </li>
          );
        })}
      </ul>
      <div className="dialog-actions">
        <button type="button" onClick={() => onAnswer([])} autoFocus>Skip these games</button>
        <button type="button" className="primary" onClick={() => onAnswer(approved)} disabled={approved.length === 0}>
          Replace selected
        </button>
      </div>
    </dialog>
  );
}

interface DeleteDialogProps {
  game: Game;
  onDelete: () => Promise<void>;
  onClose: () => void;
}

function DeleteDialog({ game, onDelete, onClose }: DeleteDialogProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [error, setError] = useState("");
  const [deleting, setDeleting] = useState(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  async function confirm() {
    setDeleting(true);
    setError("");
    try {
      await onDelete();
    } catch (e) {
      setError(`Could not delete game: ${e}`);
      setDeleting(false);
    }
  }

  return (
    <dialog
      ref={dialogRef}
      className="game-dialog"
      aria-labelledby="delete-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!deleting) onClose();
      }}
    >
      <h2 id="delete-title">Delete {game.name}?</h2>
      {!game.editFileId && <p className="hint">File ID: {game.fileId}</p>}
      <p>This only removes the game from Syncer. Its save files and backups are kept on both devices.</p>
      {error && <p className="error" role="alert">{error}</p>}
      <div className="dialog-actions">
        <button type="button" onClick={onClose} disabled={deleting} autoFocus>Cancel</button>
        <button type="button" className="danger" onClick={confirm} disabled={deleting}>
          {deleting ? "Deleting..." : "Delete game"}
        </button>
      </div>
    </dialog>
  );
}

function hasValidSources(game: SavedGame) {
  return typeof game.dataPath === "string" && (game.files === undefined || (Array.isArray(game.files) &&
    game.files.every((file) => file && typeof file.label === "string" && typeof file.path === "string")));
}

/** Labels a file by its suffix, e.g. "Game.state.auto.png" becomes "state.auto.png". */
function defaultLabel(path: string, used: string[]) {
  const name = path.split(/[\\/]/).pop() ?? "";
  const base = name.match(/.\.(state[^.]*(?:\.auto)?(?:\.png)?|ss\d+|[^.]+)$/i)?.[1] ?? "file";
  let label = base;
  for (let n = 2; used.includes(label); n++) label = `${base}-${n}`;
  return label;
}

function GameDialog({ game, existingIds, onSave, onClose }: GameDialogProps) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const nextKey = useRef(game?.files?.length ?? 0);
  const [name, setName] = useState(game?.name ?? "");
  const [fileId, setFileId] = useState(game?.fileId ?? "");
  const [multiple, setMultiple] = useState(Boolean(game?.files?.length));
  const [dataPath, setDataPath] = useState(game?.dataPath ?? "");
  const [files, setFiles] = useState<FileRow[]>(() => (game?.files ?? []).map((file, key) => ({ ...file, key })));
  const [error, setError] = useState("");
  const [choosing, setChoosing] = useState(false);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    const dialog = dialogRef.current;
    if (dialog && !dialog.open) dialog.showModal();
  }, []);

  function addFiles(paths: string[]) {
    const rows = [...files];
    for (const path of paths) {
      if (path && rows.some((row) => row.path === path)) continue;
      const label = path ? defaultLabel(path, rows.map((row) => row.label)) : "";
      rows.push({ key: nextKey.current++, label, path });
    }
    setFiles(rows);
  }

  function updateFile(key: number, changes: Partial<GameFile>) {
    setFiles((current) => current.map((file) => file.key === key ? { ...file, ...changes } : file));
  }

  function chooseMode(useMultiple: boolean) {
    setMultiple(useMultiple);
    setError("");
    if (useMultiple && files.length === 0 && dataPath.trim()) addFiles([dataPath]);
  }

  async function pick(action: () => Promise<void>) {
    setChoosing(true);
    setError("");
    try {
      await action();
    } catch (e) {
      setError(`Could not open the path picker: ${e}. You can also enter a path manually.`);
    } finally {
      setChoosing(false);
    }
  }

  const choosePath = (directory: boolean) => pick(async () => {
    const selected = await open({ directory, multiple: false });
    if (selected !== null) setDataPath(selected);
  });

  const chooseFiles = () => pick(async () => {
    const selected = await open({ directory: false, multiple: true });
    if (selected !== null) addFiles(selected);
  });

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const trimmedName = name.trim();
    const trimmedId = fileId.trim();
    if (!trimmedName || !trimmedId) {
      setError("Enter a game name and file ID.");
      return;
    }
    if (existingIds.includes(trimmedId)) {
      setError("File IDs must be unique.");
      return;
    }
    const savedFiles = files.map(({ label, path }) => ({ label: label.trim(), path }));
    if (!multiple && !dataPath.trim()) {
      setError("Enter a file or folder path.");
      return;
    }
    if (multiple) {
      if (savedFiles.length === 0) {
        setError("Add at least one file.");
        return;
      }
      if (savedFiles.some((file) => !file.label || !file.path.trim())) {
        setError("Every file needs a label and a path.");
        return;
      }
      if (new Set(savedFiles.map((file) => file.label)).size !== savedFiles.length ||
          new Set(savedFiles.map((file) => file.path)).size !== savedFiles.length) {
        setError("File labels and paths must be unique.");
        return;
      }
    }
    setSaving(true);
    setError("");
    try {
      await onSave({
        name: trimmedName,
        fileId: trimmedId,
        dataPath: multiple ? "" : dataPath,
        files: multiple ? savedFiles : [],
      });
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
      aria-labelledby="game-dialog-title"
      onCancel={(event) => {
        event.preventDefault();
        if (!saving) onClose();
      }}
    >
      <form onSubmit={submit}>
        <h2 id="game-dialog-title">{game ? `Edit files for ${game.name}` : "Add New Game"}</h2>
        {!game && (
          <>
            <label htmlFor="game-name">Game name</label>
            <input id="game-name" value={name} onChange={(e) => setName(e.target.value)} autoFocus required disabled={saving} />
            <label htmlFor="game-file-id">File ID</label>
            <input id="game-file-id" value={fileId} onChange={(e) => setFileId(e.target.value)} required disabled={saving} />
          </>
        )}
        <fieldset className="source-mode" disabled={choosing || saving}>
          <legend>What to sync</legend>
          <label>
            <input type="radio" name="source-mode" checked={!multiple} onChange={() => chooseMode(false)} />
            One file or folder
          </label>
          <label>
            <input type="radio" name="source-mode" checked={multiple} onChange={() => chooseMode(true)} />
            Multiple files
          </label>
        </fieldset>
        {multiple ? (
          <>
            <p className="hint">
              Labels match files between devices, so names and folders can differ. Files do not need to
              exist yet. If only the receiving device has a file, it is moved to a backup there. If you change a label,
              the Miyoo asks for that file's path again.
            </p>
            {files.length > 0 && (
              <ul className="file-rows">
                {files.map((file, index) => (
                  <li key={file.key}>
                    <input
                      aria-label={`Label for file ${index + 1}`}
                      placeholder="Label"
                      value={file.label}
                      onChange={(e) => updateFile(file.key, { label: e.target.value })}
                      disabled={saving}
                    />
                    <input
                      aria-label={`Path for file ${index + 1}`}
                      placeholder="Full path"
                      title={file.path}
                      value={file.path}
                      onChange={(e) => updateFile(file.key, { path: e.target.value })}
                      disabled={saving}
                    />
                    <button
                      type="button"
                      aria-label={`Remove file ${index + 1}`}
                      onClick={() => setFiles((current) => current.filter((other) => other.key !== file.key))}
                      disabled={choosing || saving}
                    >
                      Remove
                    </button>
                  </li>
                ))}
              </ul>
            )}
            <div className="path-actions">
              <button type="button" onClick={chooseFiles} disabled={choosing || saving}>Choose files</button>
              <button type="button" onClick={() => addFiles([""])} disabled={choosing || saving}>Enter path manually</button>
            </div>
          </>
        ) : (
          <>
            <label htmlFor="game-path">File or folder path</label>
            <input id="game-path" value={dataPath} onChange={(e) => setDataPath(e.target.value)} required disabled={saving} />
            <div className="path-actions">
              <button type="button" onClick={() => choosePath(false)} disabled={choosing || saving}>Choose file</button>
              <button type="button" onClick={() => choosePath(true)} disabled={choosing || saving}>Choose folder</button>
            </div>
          </>
        )}
        {error && <p className="error" role="alert">{error}</p>}
        <div className="dialog-actions">
          <button type="button" onClick={onClose} disabled={saving}>Cancel</button>
          <button type="submit" className="primary" disabled={choosing || saving}>
            {saving ? "Saving..." : game ? "Save files" : "Add game"}
          </button>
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
  const [editingGame, setEditingGame] = useState<Game | null>(null);
  const [deletingGame, setDeletingGame] = useState<Game | null>(null);
  const nextGameKey = useRef(0);
  const [conflicts, setConflicts] = useState<Conflict[]>([]);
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
          (game) => !game || typeof game.name !== "string" || !hasValidSources(game) ||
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

  useEffect(() => {
    let active = true;
    let unlisten: UnlistenFn | undefined;
    listen<Conflict[]>("syncer://conflicts", (event) => {
      if (active) setConflicts(event.payload);
    })
      .then((stop) => {
        if (active) unlisten = stop;
        else stop();
      })
      .catch((e) => {
        if (active) setStatus(`Could not listen for sync conflicts: ${e}`);
      });
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  async function cancelSync() {
    setStatus("Cancelling...");
    try {
      await invoke("cancel_sync");
    } catch (e) {
      setStatus(`Could not cancel the sync: ${e}`);
    }
  }

  async function answerConflicts(approved: string[]) {
    setConflicts([]);
    try {
      await invoke("answer_conflicts", { approved });
    } catch (e) {
      setStatus(`Could not continue the sync: ${e}`);
    }
  }

  async function addGame(game: SavedGame & { fileId: string }) {
    const saved = await invoke<SavedGame & { fileId: string }>("add_game", { game });
    const key = `added-${nextGameKey.current++}`;
    setGames((current) => [...current, {
      ...saved,
      key,
      savedIndex: current.length,
      editFileId: false,
      direction: "none",
    }]);
    setShowAddGame(false);
    setStatus("Game saved.");
  }

  async function saveSources(game: Game, { dataPath, files }: GameSources) {
    const saved = await invoke<SavedGame>("set_game_sources", {
      index: game.savedIndex,
      previous: { name: game.name, fileId: game.fileId, dataPath: game.dataPath, files: game.files },
      dataPath,
      files,
    });
    setGames((current) => current.map((item) =>
      item.key === game.key ? { ...item, dataPath: saved.dataPath, files: saved.files } : item,
    ));
    setEditingGame(null);
    setStatus("Files saved.");
  }

  async function deleteGame(game: Game) {
    await invoke("delete_game", {
      index: game.savedIndex,
      // An ID that is still being entered has not been saved.
      previous: {
        name: game.name,
        fileId: game.editFileId ? "" : game.fileId,
        dataPath: game.dataPath,
        files: game.files,
      },
    });
    setGames((current) => current
      .filter((item) => item.key !== game.key)
      .map((item) => item.savedIndex > game.savedIndex ? { ...item, savedIndex: item.savedIndex - 1 } : item));
    setDeletingGame(null);
    setStatus(`${game.name} deleted. Its save files were kept.`);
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
    const selectedGames = selected.map(({ name, fileId, dataPath, files }) => ({
      name,
      fileId: fileId.trim(),
      dataPath,
      files,
    }));
    setBusy(true);
    setStatus("Waiting for client selections and syncing...");
    try {
      const result = await invoke<string>("submit_game_plan", { gamePlan, games: selectedGames });
      setStatus(result);
      // The next sync is usually in the other direction, so never reuse an old choice.
      setGames((current) => current.map((game) => ({ ...game, direction: "none" })));
    } catch (e) {
      setStatus(`Sync failed: ${e}`);
    } finally {
      setConflicts([]);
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
            <p>Choose an action for each game. Selections reset after each sync.</p>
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
                  {!game.editFileId && (
                    <button type="button" className="game-action" onClick={() => setEditingGame(game)} disabled={busy}>
                      Edit files
                    </button>
                  )}
                  <button
                    type="button"
                    className="game-action"
                    aria-label={`Delete ${game.name}`}
                    onClick={() => setDeletingGame(game)}
                    disabled={busy || savingId !== null}
                  >
                    Delete
                  </button>
                  {game.files?.length ? (
                    <ul className="game-files">
                      {game.files.map((file) => (
                        <li key={file.label}><span className="badge">{file.label}</span> {file.path}</li>
                      ))}
                    </ul>
                  ) : (
                    <span className="game-path">{game.dataPath}</span>
                  )}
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
          {status && <p className="status">{status}</p>}
        </div>
        <div className="sync-actions">
          {busy && <button type="button" onClick={cancelSync}>Cancel</button>}
          <button type="button" className="primary sync-button" onClick={sync} disabled={!connected || !tailscale.running || busy || loadingGames || savingId !== null || games.every((game) => game.direction === "none")}>
            {busy ? "Syncing..." : "Sync"}
          </button>
        </div>
      </footer>

      {showAddGame && (
        <GameDialog
          existingIds={games.map((game) => game.fileId.trim())}
          onSave={addGame}
          onClose={() => setShowAddGame(false)}
        />
      )}
      {conflicts.length > 0 && (
        <ConflictDialog conflicts={conflicts} games={games} onAnswer={answerConflicts} />
      )}
      {deletingGame && (
        <DeleteDialog
          game={deletingGame}
          onDelete={() => deleteGame(deletingGame)}
          onClose={() => setDeletingGame(null)}
        />
      )}
      {editingGame && (
        <GameDialog
          game={editingGame}
          existingIds={[]}
          onSave={(sources) => saveSources(editingGame, sources)}
          onClose={() => setEditingGame(null)}
        />
      )}
    </main>
  );
}

export default App;
