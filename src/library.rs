use crate::yt::Video;
use serde::{Deserialize, Serialize};
use std::env;
use std::io::{self, Write};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub name: String,
    pub videos: Vec<Video>,
}

impl Playlist {
    /// `false` when the video is already in the playlist.
    pub fn add(&mut self, video: &Video) -> bool {
        if self.videos.iter().any(|v| v.id == video.id) {
            return false;
        }
        self.videos.push(video.clone());
        true
    }

    /// `before` is an index into the list as it was before the move, from `0` to `len`.
    pub fn move_video(&mut self, from: usize, before: usize) -> usize {
        let video = self.videos.remove(from);
        let to = if before > from { before - 1 } else { before };
        self.videos.insert(to, video);
        to
    }

    pub fn summary(&self) -> String {
        let n = self.videos.len();
        let songs = if n == 1 { "1 song".to_owned() } else { format!("{n} songs") };
        let minutes = (self.videos.iter().filter_map(|v| v.duration).sum::<f64>() / 60.0).round() as u64;
        match (minutes / 60, minutes % 60) {
            (0, 0) => songs,
            (0, m) => format!("{songs}  ·  {m} min"),
            (h, m) => format!("{songs}  ·  {h} hr {m} min"),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Library {
    pub playlists: Vec<Playlist>,
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Library {
    /// The message explains why saved playlists couldn't be loaded.
    pub fn open() -> (Self, Option<String>) {
        match data_dir() {
            Some(dir) => Self::load(dir.join("playlists.json")),
            None => (Self::default(), Some("Couldn't find a folder to save playlists in".into())),
        }
    }

    fn load(path: PathBuf) -> (Self, Option<String>) {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return (Self { path: Some(path), ..Self::default() }, None);
            }
            // Without a path nothing is saved, so a file we can't read is never overwritten.
            Err(e) => return (Self::default(), Some(format!("Couldn't read playlists: {e}"))),
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(library) => (Self { path: Some(path), ..library }, None),
            Err(e) => {
                let backup = path.with_extension("json.bak");
                if let Err(rename) = std::fs::rename(&path, &backup) {
                    return (Self::default(), Some(format!("Couldn't read playlists: {e} ({rename})")));
                }
                let message = format!("Couldn't read playlists, moved them to {}", backup.display());
                (Self { path: Some(path), ..Self::default() }, Some(message))
            }
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let path = self.path.as_ref().ok_or("nowhere to save them")?;
        let tmp = path.with_extension("json.tmp");
        let write = || -> io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(self)?)?;
            // Flush to disk before the swap so a power loss can't leave an empty file behind.
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        };
        write().map_err(|e| e.to_string())
    }

    pub fn default_name(&self) -> String {
        (1..)
            .map(|n| format!("Playlist {n}"))
            .find(|name| self.playlists.iter().all(|p| &p.name != name))
            .expect("unbounded range")
    }
}

fn data_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        PathBuf::from(env::var_os("HOME")?).join("Library").join("Application Support")
    } else {
        match env::var_os("XDG_DATA_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => PathBuf::from(env::var_os("HOME")?).join(".local").join("share"),
        }
    };
    Some(base.join("fast.yt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str) -> Video {
        Video { id: id.into(), title: format!("Song {id}"), ..Default::default() }
    }

    fn playlist(ids: &[&str]) -> Playlist {
        Playlist { name: "Mix".into(), videos: ids.iter().map(|id| video(id)).collect() }
    }

    fn ids(p: &Playlist) -> Vec<&str> {
        p.videos.iter().map(|v| v.id.as_str()).collect()
    }

    fn temp_path(test: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("fastyt-test-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("playlists.json")
    }

    #[test]
    fn add_skips_duplicates() {
        let mut p = playlist(&["a"]);
        assert!(p.add(&video("b")));
        assert!(!p.add(&video("a")));
        assert_eq!(ids(&p), ["a", "b"]);
    }

    #[test]
    fn move_video_inserts_before_the_target() {
        let moved = |from, before| {
            let mut p = playlist(&["a", "b", "c", "d"]);
            let to = p.move_video(from, before);
            (ids(&p).join(""), to)
        };
        assert_eq!(moved(0, 3), ("bcad".to_owned(), 2));
        assert_eq!(moved(0, 4), ("bcda".to_owned(), 3));
        assert_eq!(moved(3, 0), ("dabc".to_owned(), 0));
        assert_eq!(moved(2, 1), ("acbd".to_owned(), 1));
        assert_eq!(moved(1, 1), ("abcd".to_owned(), 1));
        assert_eq!(moved(1, 2), ("abcd".to_owned(), 1));
    }

    #[test]
    fn summaries() {
        let with = |durations: &[Option<f64>]| Playlist {
            name: String::new(),
            videos: durations.iter().map(|d| Video { duration: *d, ..Default::default() }).collect(),
        };
        assert_eq!(with(&[]).summary(), "0 songs");
        assert_eq!(with(&[None]).summary(), "1 song");
        assert_eq!(with(&[Some(200.0), Some(130.0)]).summary(), "2 songs  ·  6 min");
        assert_eq!(with(&[Some(3600.0), Some(300.0), None]).summary(), "3 songs  ·  1 hr 5 min");
    }

    #[test]
    fn default_names_fill_gaps() {
        let mut library = Library::default();
        assert_eq!(library.default_name(), "Playlist 1");
        library.playlists = vec![
            Playlist { name: "Playlist 1".into(), ..Default::default() },
            Playlist { name: "Playlist 3".into(), ..Default::default() },
        ];
        assert_eq!(library.default_name(), "Playlist 2");
    }

    #[test]
    fn saves_and_loads() {
        let path = temp_path("roundtrip");
        let (mut library, message) = Library::load(path.clone());
        assert_eq!(message, None);
        assert!(library.playlists.is_empty());

        library.playlists = vec![playlist(&["a", "b"]), Playlist { name: "Empty".into(), videos: Vec::new() }];
        library.save().unwrap();

        let (loaded, message) = Library::load(path.clone());
        assert_eq!(message, None);
        assert_eq!(loaded.playlists, library.playlists);

        library.playlists.remove(0);
        library.save().unwrap();
        assert_eq!(Library::load(path.clone()).0.playlists, [Playlist { name: "Empty".into(), videos: Vec::new() }]);
        assert!(!path.with_extension("json.tmp").exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn unreadable_file_is_moved_aside() {
        let path = temp_path("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        let backup = path.with_extension("json.bak");

        let (library, message) = Library::load(path.clone());

        assert!(library.playlists.is_empty());
        assert_eq!(message, Some(format!("Couldn't read playlists, moved them to {}", backup.display())));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "not json");
        assert!(!path.exists());
        library.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\n  \"playlists\": []\n}");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn library_without_a_path_refuses_to_save() {
        assert_eq!(Library::default().save(), Err("nowhere to save them".to_owned()));
    }
}
