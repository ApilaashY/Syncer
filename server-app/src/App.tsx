import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./App.css";

interface Game {
  name: string;
  dataPath: string;
}

function App() {
  const [busy, setBusy] = useState(false);
  const [status, setStatus] = useState("Idle");
  const [games, setGames] = useState<Game[]>([]);

  useEffect(() => {
    invoke<Game[]>("load_games")
      .then(setGames)
      .catch((e) => setStatus(`Failed to load games: ${e}`));
  }, []);

  async function updateGames(next: Game[]) {
    setGames(next);
    try {
      await invoke("save_games", { games: next });
    } catch (e) {
      setStatus(`Failed to save games: ${e}`);
    }
  }

  async function run() {
    setBusy(true);
    setStatus("Starting Tailscale and waiting for the client...");
    try {
      setStatus(await invoke<string>("connect_and_sync"));
    } catch (e) {
      setStatus(`Error: ${e}`);
    } finally {
      setBusy(false);
    }
  }

  function addGame() {
    const name = prompt("Enter game name");
    const dataPath = prompt("Enter game data path");
    if (name && dataPath) {
      updateGames([...games, { name, dataPath }]);
    }
  }

  return (
    <main className="container">
      <h1>Syncer Server</h1>
      <button onClick={run} disabled={busy}>
        {busy ? "Waiting..." : "Connect & Sync"}
      </button>
      <ul>
        {games.map((game) => (
          <li key={game.name}>{game.name}</li>
        ))}
        {games.length === 0 && <li>No games available</li>}
        <button onClick={addGame}>Add New Game</button>
      </ul>
      <p>{status}</p>
    </main>
  );
}

export default App;
