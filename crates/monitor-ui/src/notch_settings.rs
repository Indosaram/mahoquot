use std::path::{Path, PathBuf};

use crate::notch::VerticalAnchor;

pub fn store_path(home: &Path) -> PathBuf {
    home.join(".mahoquot/notch.json")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct NotchSettings {
    position: VerticalAnchor,
}

pub fn save(path: &Path, position: VerticalAnchor) -> Result<(), String> {
    let data =
        serde_json::to_vec(&NotchSettings { position }).map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, data).map_err(|error| error.to_string())?;
    std::fs::rename(temporary, path).map_err(|error| error.to_string())
}

pub fn load_or_default(path: &Path) -> VerticalAnchor {
    std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice::<NotchSettings>(&data).ok())
        .map(|settings| settings.position)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mahoquot-notch-settings-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn saved_position_round_trips_through_disk() {
        let path = scratch("round-trip");
        let _ = std::fs::remove_file(&path);
        assert_eq!(load_or_default(&path), VerticalAnchor::Middle);

        save(&path, VerticalAnchor::Bottom).expect("save notch position");
        assert_eq!(load_or_default(&path), VerticalAnchor::Bottom);

        save(&path, VerticalAnchor::Top).expect("overwrite notch position");
        assert_eq!(load_or_default(&path), VerticalAnchor::Top);
        std::fs::remove_file(&path).expect("clean scratch file");
    }

    #[test]
    fn corrupt_file_keeps_the_default_instead_of_failing() {
        let path = scratch("corrupt");
        std::fs::write(&path, b"{\"position\":\"sideways\"").expect("write corrupt file");
        assert_eq!(load_or_default(&path), VerticalAnchor::Middle);
        std::fs::remove_file(&path).expect("clean scratch file");
    }

    #[test]
    fn saving_creates_a_missing_settings_directory() {
        let root = std::env::temp_dir().join(format!(
            "mahoquot-notch-settings-{}-nested",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let path = store_path(&root);

        save(&path, VerticalAnchor::Top).expect("save into a directory that does not exist yet");
        assert_eq!(load_or_default(&path), VerticalAnchor::Top);
        std::fs::remove_dir_all(&root).expect("clean scratch directory");
    }
}
