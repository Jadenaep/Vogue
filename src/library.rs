use std::{
    fs,
    io::{self, Write},
    path::Path,
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Deserialize, Serialize)]
pub struct SavedPage {
    pub title: String,
    pub url: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Library {
    pub favorites: Vec<SavedPage>,
    pub reading_list: Vec<SavedPage>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            favorites: [
                ("GitHub", "https://github.com/"),
                ("Wikipedia", "https://www.wikipedia.org/"),
                ("OpenStreetMap", "https://www.openstreetmap.org/"),
            ]
            .into_iter()
            .map(|(title, url)| SavedPage {
                title: title.into(),
                url: url.into(),
            })
            .collect(),
            reading_list: Vec::new(),
        }
    }
}

pub fn read_settings<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(contents) => Ok(serde_json::from_slice(&contents)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

pub fn write_settings<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}

pub fn write_atomic(path: &Path, value: &[u8]) -> io::Result<()> {
    let directory = path.parent().expect("settings have a parent directory");
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(value)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
