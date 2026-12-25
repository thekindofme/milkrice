//! Folders, the notes and recurring series in them, and what folder suggestions read.
use super::Store;
use anyhow::Result;
use chrono::Utc;
use rusqlite::params;
use serde::{Deserialize, Serialize};

/// Folder colours, in the order new folders take them.
pub const FOLDER_COLORS: [&str; 8] = ["ember", "sage", "blue", "amber", "violet", "teal", "rose", "slate"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Folder {
    pub id: String,
    pub name: String,
    /// One of [`FOLDER_COLORS`].
    #[serde(default)]
    pub color: String,
    /// Notes in the folder.
    #[serde(default)]
    pub count: usize,
}

fn valid_folder_name(name: &str) -> Result<&str> {
    let name = name.trim();
    anyhow::ensure!(!name.is_empty(), "folder name is empty");
    anyhow::ensure!(name.chars().count() <= 60, "folder name is too long");
    Ok(name)
}

impl Store {
    /// All folders, alphabetical, with note counts. Empty on a database without folders.
    pub fn list_folders(&self) -> Result<Vec<Folder>> {
        let c = self.conn.lock();
        let Ok(mut st) = c.prepare(
            "SELECT f.id, f.name, (SELECT COUNT(*) FROM meeting_folders mf WHERE mf.folder_id=f.id), f.color
             FROM folders f ORDER BY f.name COLLATE NOCASE",
        ) else {
            return Ok(vec![]);
        };
        let rows = st.query_map([], |r| {
            Ok(Folder { id: r.get(0)?, name: r.get(1)?, count: r.get::<_, i64>(2)? as usize, color: r.get::<_, String>(3).unwrap_or_default() })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Create a folder, or return the existing one with the same name (ignoring case).
    pub fn create_folder(&self, name: &str) -> Result<Folder> {
        let name = valid_folder_name(name)?;
        let mut folders = self.list_folders()?;
        if let Some(i) = folders.iter().position(|f| f.name.eq_ignore_ascii_case(name)) {
            return Ok(folders.swap_remove(i));
        }
        // The first colour no folder uses yet (cycling once all are taken).
        let used: Vec<String> = folders.into_iter().map(|f| f.color).collect();
        let color = FOLDER_COLORS
            .iter()
            .find(|c| !used.iter().any(|u| u == *c))
            .unwrap_or(&FOLDER_COLORS[used.len() % FOLDER_COLORS.len()])
            .to_string();
        let f = Folder { id: uuid::Uuid::new_v4().to_string(), name: name.to_string(), count: 0, color };
        self.conn.lock().execute(
            "INSERT INTO folders (id,name,created_at,color) VALUES (?1,?2,?3,?4)",
            params![f.id, f.name, Utc::now().to_rfc3339(), f.color],
        )?;
        Ok(f)
    }

    pub fn rename_folder(&self, id: &str, name: &str) -> Result<()> {
        let name = valid_folder_name(name)?;
        if self.list_folders()?.iter().any(|f| f.id != id && f.name.eq_ignore_ascii_case(name)) {
            anyhow::bail!("there's already a folder called {name}");
        }
        self.conn.lock().execute("UPDATE folders SET name=?2 WHERE id=?1", params![id, name])?;
        Ok(())
    }

    pub fn set_folder_color(&self, id: &str, color: &str) -> Result<()> {
        anyhow::ensure!(FOLDER_COLORS.contains(&color), "unknown colour {color}");
        self.conn.lock().execute("UPDATE folders SET color=?2 WHERE id=?1", params![id, color])?;
        Ok(())
    }

    /// Delete a folder. Its notes are kept; they just leave the folder.
    pub fn delete_folder(&self, id: &str) -> Result<()> {
        self.conn.lock().execute("DELETE FROM folders WHERE id=?1", [id])?;
        Ok(())
    }

    /// Folders a note is in.
    pub fn folders_of(&self, meeting_id: &str) -> Result<Vec<Folder>> {
        let c = self.conn.lock();
        let Ok(mut st) = c.prepare(
            "SELECT f.id, f.name, f.color FROM folders f JOIN meeting_folders mf ON mf.folder_id=f.id
             WHERE mf.meeting_id=?1 ORDER BY f.name COLLATE NOCASE",
        ) else {
            return Ok(vec![]);
        };
        let rows = st.query_map([meeting_id], |r| Ok(Folder { id: r.get(0)?, name: r.get(1)?, count: 0, color: r.get::<_, String>(2).unwrap_or_default() }))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_meeting_folder(&self, meeting_id: &str, folder_id: &str, on: bool) -> Result<()> {
        let c = self.conn.lock();
        if on {
            c.execute("INSERT OR IGNORE INTO meeting_folders (meeting_id, folder_id) VALUES (?1,?2)", params![meeting_id, folder_id])?;
        } else {
            c.execute("DELETE FROM meeting_folders WHERE meeting_id=?1 AND folder_id=?2", params![meeting_id, folder_id])?;
        }
        Ok(())
    }

    /// Every filed note as `(folder_id, info)`, for suggestions. Text is capped per note.
    pub fn filed_notes(&self) -> Result<Vec<(String, crate::folders::NoteInfo)>> {
        let c = self.conn.lock();
        let Ok(mut st) = c.prepare(
            "SELECT mf.folder_id, m.title, m.attendees, substr(CASE WHEN m.enhanced<>'' THEN m.enhanced ELSE m.notes END, 1, 4000), m.event_id IS NOT NULL
             FROM meeting_folders mf JOIN meetings m ON m.id=mf.meeting_id",
        ) else {
            return Ok(vec![]);
        };
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                crate::folders::NoteInfo {
                    title: r.get(1)?,
                    attendees: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                    text: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    from_calendar: r.get(4)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Folders that auto-collect calendar notes with this series key.
    pub fn series_folders(&self, series: &str) -> Result<Vec<String>> {
        if series.is_empty() {
            return Ok(vec![]);
        }
        let c = self.conn.lock();
        let Ok(mut st) = c.prepare("SELECT folder_id FROM folder_series WHERE series=?1") else { return Ok(vec![]) };
        let rows = st.query_map([series], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_series_folder(&self, series: &str, folder_id: &str, on: bool) -> Result<()> {
        anyhow::ensure!(!series.is_empty(), "this note has no recurring series");
        let c = self.conn.lock();
        if on {
            c.execute("INSERT OR IGNORE INTO folder_series (series, folder_id) VALUES (?1,?2)", params![series, folder_id])?;
        } else {
            c.execute("DELETE FROM folder_series WHERE series=?1 AND folder_id=?2", params![series, folder_id])?;
        }
        Ok(())
    }

    pub fn folder_hint(&self, meeting_id: &str) -> Option<String> {
        self.conn
            .lock()
            .query_row("SELECT hint FROM folder_hints WHERE meeting_id=?1", [meeting_id], |r| r.get(0))
            .ok()
    }

    pub fn set_folder_hint(&self, meeting_id: &str, hint: &str) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO folder_hints (meeting_id, hint) VALUES (?1,?2) ON CONFLICT(meeting_id) DO UPDATE SET hint=excluded.hint",
            params![meeting_id, hint],
        )?;
        Ok(())
    }
}
