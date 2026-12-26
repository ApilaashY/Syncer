//! Remembers each game's contents after its last sync, to warn before newer data is replaced.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use syncer_client::protocol::ItemReply;
use syncer_client::transfer;

/// Fingerprints of both copies after a sync. They can differ, because syncing a folder
/// keeps extra files on the receiver.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LastSync {
    pub laptop: Option<String>,
    pub miyoo: Option<String>,
}

pub struct History {
    path: PathBuf,
    games: BTreeMap<String, LastSync>,
}

impl History {
    /// A missing or damaged file only means that the user is warned more often.
    pub fn load(path: PathBuf) -> Self {
        let games = match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|e| {
                eprintln!("Ignoring invalid sync history: {e}");
                BTreeMap::new()
            }),
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    eprintln!("Could not read sync history: {e}");
                }
                BTreeMap::new()
            }
        };
        Self { path, games }
    }

    pub fn get(&self, id: &str) -> Option<&LastSync> {
        self.games.get(id)
    }

    pub fn record(&mut self, id: &str, last: LastSync) {
        self.games.insert(id.to_string(), last);
        let result = serde_json::to_vec_pretty(&self.games)
            .map_err(io::Error::other)
            .and_then(|data| transfer::write_atomic(&self.path, &data));
        if let Err(e) = result {
            eprintln!("Could not save sync history: {e}");
        }
    }
}

/// A game whose sync would discard data that has not been synced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub file_id: String,
    pub reasons: Vec<String>,
}

/// Explain what a sync would discard, if anything.
pub fn find_conflict(
    file_id: &str,
    client_sends: bool,
    laptop: &ItemReply,
    miyoo: &ItemReply,
    last: Option<&LastSync>,
) -> Option<Conflict> {
    let (from, to, target) = if client_sends {
        (miyoo, laptop, "laptop")
    } else {
        (laptop, miyoo, "Miyoo")
    };
    if to.digest.is_none() || to.digest == from.digest {
        return None;
    }
    let mut reasons = Vec::new();
    match last {
        None => reasons.push(format!(
            "The {target} already has different data, and this game has not been synced before."
        )),
        Some(last) => {
            let (last_from, last_to) = if client_sends {
                (&last.miyoo, &last.laptop)
            } else {
                (&last.laptop, &last.miyoo)
            };
            if *last_to != to.digest {
                reasons.push(if *last_from == from.digest {
                    format!(
                        "Only the {target} copy has changed since the last sync, \
                         so this may be the wrong direction."
                    )
                } else {
                    "Both copies have changed since the last sync.".to_string()
                });
            }
        }
    }
    let removed: Vec<&str> = to
        .present
        .iter()
        .filter(|label| !from.present.contains(label))
        .map(String::as_str)
        .collect();
    if !removed.is_empty() {
        reasons.push(format!(
            "Not on the sending device, so these will be moved to the {target}'s backup: {}.",
            removed.join(", ")
        ));
    }
    (!reasons.is_empty()).then(|| Conflict {
        file_id: file_id.to_string(),
        reasons,
    })
}

pub fn describe(source: &transfer::DataSource) -> io::Result<ItemReply> {
    Ok(ItemReply {
        accepted: true,
        reason: None,
        digest: source.digest()?,
        present: source.present_labels()?,
    })
}

pub fn history_file(dir: &Path) -> PathBuf {
    dir.join("sync-history.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(digest: &str, present: &[&str]) -> ItemReply {
        ItemReply {
            accepted: true,
            reason: None,
            digest: (!digest.is_empty()).then(|| digest.to_string()),
            present: present.iter().map(|label| label.to_string()).collect(),
        }
    }

    #[test]
    fn warns_only_when_unsynced_data_would_be_lost() {
        let last = LastSync {
            laptop: Some("old".into()),
            miyoo: Some("old".into()),
        };
        let check = |laptop: &str, miyoo: &str, last: Option<&LastSync>| {
            find_conflict("id", false, &copy(laptop, &[]), &copy(miyoo, &[]), last)
                .map(|conflict| conflict.reasons.join(" "))
        };
        assert_eq!(check("new", "old", Some(&last)), None);
        assert_eq!(check("new", "", None), None);
        assert_eq!(check("same", "same", None), None);
        assert!(check("new", "x", None).unwrap().contains("not been synced"));
        assert!(
            check("old", "played", Some(&last))
                .unwrap()
                .contains("wrong direction")
        );
        assert!(
            check("new", "played", Some(&last))
                .unwrap()
                .contains("Both copies")
        );
        // The same contents are safe to upload from the Miyoo.
        assert_eq!(
            find_conflict("id", true, &copy("old", &[]), &copy("played", &[]), Some(&last)),
            None
        );
        let removed = find_conflict(
            "id",
            false,
            &copy("new", &["srm"]),
            &copy("old", &["srm", "state"]),
            Some(&last),
        )
        .unwrap();
        assert_eq!(removed.reasons.len(), 1);
        assert!(removed.reasons[0].contains("backup: state."));
    }
}
