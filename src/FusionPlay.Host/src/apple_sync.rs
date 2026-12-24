//! Synchronization preferences for the Apple audio output paths.
use super::*;

#[cfg(target_os = "macos")]
const SETTINGS_FILENAME: &str = "macos-sync.json";
#[cfg(target_os = "ios")]
const SETTINGS_FILENAME: &str = "ios-sync.json";

#[derive(Default, Serialize, Deserialize)]
struct SyncSettings {
    #[serde(default)]
    adjustment_ms: i32,
}

fn validate_limit(value: i32, limit: i32) -> Result<i32> {
    if !(-limit..=limit).contains(&value) {
        return Err(HostError::InvalidConfig {
            message: format!("Sync adjustment must be -{limit} to {limit} ms"),
        });
    }
    Ok(value)
}

/// The old global file is retained unchanged, including after Mac migration.
fn load_global(data: &Path) -> Result<i32> {
    match fs::read(data.join(SETTINGS_FILENAME)) {
        Ok(bytes) => validate_limit(
            serde_json::from_slice::<SyncSettings>(&bytes)
                .map_err(storage)?
                .adjustment_ms,
            200,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(storage(e)),
    }
}

#[cfg(target_os = "macos")]
const CALIBRATION_FILENAME: &str = "macos-output-calibration.json";

#[cfg(target_os = "macos")]
#[derive(Default, Serialize, Deserialize)]
struct OutputCalibrationFile {
    #[serde(default)]
    outputs_ms: BTreeMap<String, i32>,
    #[serde(default)]
    legacy_migrated: bool,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct OutputSyncCalibration {
    pub output_device_id: String,
    pub adjustment_ms: i32,
}

#[cfg(target_os = "macos")]
fn output_key(settings: &Settings) -> Result<String> {
    if !settings.output_device.is_empty() {
        return Ok(settings.output_device.clone());
    }
    Ok(audio_devices()?
        .into_iter()
        .find(|output| output.is_default)
        .map(|output| output.id)
        .unwrap_or_default())
}

#[cfg(target_os = "macos")]
fn load_outputs(data: &Path) -> Result<OutputCalibrationFile> {
    match fs::read(data.join(CALIBRATION_FILENAME)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(storage),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(OutputCalibrationFile::default()),
        Err(e) => Err(storage(e)),
    }
}

/// Bind the legacy value to one real output exactly once. Keeping the original
/// file intact makes migration reversible and never flattens later per-output
/// preferences back into a global value. An unavailable default is not an ID.
#[cfg(target_os = "macos")]
fn outputs_for(data: &Path, key: &str) -> Result<OutputCalibrationFile> {
    let mut file = load_outputs(data)?;
    if !file.legacy_migrated && !key.is_empty() && data.join(SETTINGS_FILENAME).exists() {
        let legacy = load_global(data)?;
        file.outputs_ms.entry(key.to_owned()).or_insert(legacy);
        file.legacy_migrated = true;
        save_json(&data.join(CALIBRATION_FILENAME), &file)?;
    }
    Ok(file)
}

#[cfg(target_os = "macos")]
fn calibration_for(data: &Path, key: String) -> Result<OutputSyncCalibration> {
    if key.is_empty() {
        return Ok(OutputSyncCalibration {
            output_device_id: key,
            adjustment_ms: 0,
        });
    }
    let file = outputs_for(data, &key)?;
    let value = validate_limit(*file.outputs_ms.get(&key).unwrap_or(&0), 500)?;
    Ok(OutputSyncCalibration {
        output_device_id: key,
        adjustment_ms: value,
    })
}

#[cfg(target_os = "macos")]
fn save_output(data: &Path, current: &str, expected: &str, millis: i32) -> Result<i32> {
    if expected.is_empty() || current != expected {
        return Err(HostError::InvalidConfig {
            message: "The current audio output changed; refresh it before adjusting sync".into(),
        });
    }
    let value = validate_limit(millis, 500)?;
    let mut file = outputs_for(data, current)?;
    file.outputs_ms.insert(expected.to_owned(), value);
    file.legacy_migrated = true;
    save_json(&data.join(CALIBRATION_FILENAME), &file)?;
    Ok(value)
}

pub(super) fn apply(data: &Path, settings: &Settings) -> Result<()> {
    #[cfg(target_os = "macos")]
    let value = calibration_for(data, output_key(settings)?)?.adjustment_ms;
    #[cfg(target_os = "ios")]
    let value = {
        let _ = settings;
        load_global(data)?
    };
    fusionplay_miplay_sdk::media::set_apple_sync_adjustment_millis(value);
    Ok(())
}

#[uniffi::export]
impl Receiver {
    /// Compatibility accessor: on Mac this resolves the currently applied output.
    pub fn sync_adjustment(&self) -> Result<i32> {
        #[cfg(target_os = "macos")]
        {
            Ok(self.output_sync_calibration()?.adjustment_ms)
        }
        #[cfg(target_os = "ios")]
        {
            load_global(&self.data)
        }
    }

    /// Compatibility setter: new Mac clients should submit the captured ID via
    /// set_output_sync_calibration, so an intervening route change is rejected.
    pub fn set_sync_adjustment(&self, millis: i32) -> Result<()> {
        let _operation = self.operations.lock().map_err(storage)?;
        #[cfg(target_os = "macos")]
        let value = {
            let settings = self.settings.lock().map_err(storage)?.clone();
            let key = output_key(&settings)?;
            save_output(&self.data, &key, &key, millis)?
        };
        #[cfg(target_os = "ios")]
        let value = {
            let value = validate_limit(millis, 200)?;
            save_json(
                &self.data.join(SETTINGS_FILENAME),
                &SyncSettings {
                    adjustment_ms: value,
                },
            )?;
            value
        };
        fusionplay_miplay_sdk::media::set_apple_sync_adjustment_millis(value);
        Ok(())
    }
}

// Keep the entire export block out of iOS macro expansion, not only its methods.
#[cfg(target_os = "macos")]
#[uniffi::export]
impl Receiver {
    pub fn output_sync_calibration(&self) -> Result<OutputSyncCalibration> {
        let _operation = self.operations.lock().map_err(storage)?;
        let settings = self.settings.lock().map_err(storage)?.clone();
        calibration_for(&self.data, output_key(&settings)?)
    }

    pub fn set_output_sync_calibration(
        &self,
        expected_output_device_id: String,
        millis: i32,
    ) -> Result<()> {
        let _operation = self.operations.lock().map_err(storage)?;
        let settings = self.settings.lock().map_err(storage)?.clone();
        let key = output_key(&settings)?;
        let value = save_output(&self.data, &key, &expected_output_device_id, millis)?;
        fusionplay_miplay_sdk::media::set_apple_sync_adjustment_millis(value);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("fusionplay-apple-sync-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(target_os = "ios")]
    #[test]
    fn sync_preference_defaults_persists_and_rejects_invalid_values() {
        let dir = Directory::new();
        let receiver = Receiver::new(dir.0.to_string_lossy().into()).unwrap();
        assert_eq!(receiver.sync_adjustment().unwrap(), 0);
        for value in [-200, 200, -35] {
            receiver.set_sync_adjustment(value).unwrap();
            assert_eq!(receiver.sync_adjustment().unwrap(), value);
        }
        assert!(receiver.set_sync_adjustment(201).is_err());
        assert!(receiver.set_sync_adjustment(-201).is_err());
        drop(receiver);
        let restored = Receiver::new(dir.0.to_string_lossy().into()).unwrap();
        assert_eq!(restored.sync_adjustment().unwrap(), -35);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn outputs_are_independent_persistent_and_bounded() {
        let dir = Directory::new();
        assert_eq!(
            calibration_for(&dir.0, "speaker-a".into())
                .unwrap()
                .adjustment_ms,
            0
        );
        assert!(
            !dir.0.join(CALIBRATION_FILENAME).exists(),
            "A default read must not write settings"
        );
        for value in [-500, 500, -35] {
            save_output(&dir.0, "speaker-a", "speaker-a", value).unwrap();
            assert_eq!(
                calibration_for(&dir.0, "speaker-a".into())
                    .unwrap()
                    .adjustment_ms,
                value
            );
        }
        assert_eq!(
            calibration_for(&dir.0, "speaker-b".into())
                .unwrap()
                .adjustment_ms,
            0
        );
        save_output(&dir.0, "speaker-b", "speaker-b", 75).unwrap();
        assert_eq!(
            calibration_for(&dir.0, "speaker-a".into())
                .unwrap()
                .adjustment_ms,
            -35
        );
        assert_eq!(
            calibration_for(&dir.0, "speaker-b".into())
                .unwrap()
                .adjustment_ms,
            75
        );
        let before = fs::read(dir.0.join(CALIBRATION_FILENAME)).unwrap();
        assert!(save_output(&dir.0, "speaker-a", "speaker-b", 20).is_err());
        assert!(save_output(&dir.0, "speaker-a", "", 20).is_err());
        for invalid in [501, -501, i32::MIN, i32::MAX] {
            assert!(save_output(&dir.0, "speaker-a", "speaker-a", invalid).is_err());
        }
        assert_eq!(fs::read(dir.0.join(CALIBRATION_FILENAME)).unwrap(), before);
        assert_eq!(
            calibration_for(&dir.0, "speaker-a".into())
                .unwrap()
                .adjustment_ms,
            -35
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_global_is_bound_once_without_rewriting_the_original() {
        let dir = Directory::new();
        let legacy = br#"{"adjustment_ms":-125}"#;
        fs::write(dir.0.join(SETTINGS_FILENAME), legacy).unwrap();
        assert_eq!(
            calibration_for(&dir.0, String::new())
                .unwrap()
                .adjustment_ms,
            0
        );
        assert!(
            !dir.0.join(CALIBRATION_FILENAME).exists(),
            "No device is not a migration target"
        );
        assert_eq!(
            calibration_for(&dir.0, "original-speaker".into())
                .unwrap()
                .adjustment_ms,
            -125
        );
        assert_eq!(fs::read(dir.0.join(SETTINGS_FILENAME)).unwrap(), legacy);
        assert_eq!(
            calibration_for(&dir.0, "new-speaker".into())
                .unwrap()
                .adjustment_ms,
            0
        );
        save_output(&dir.0, "new-speaker", "new-speaker", 300).unwrap();
        assert_eq!(
            calibration_for(&dir.0, "original-speaker".into())
                .unwrap()
                .adjustment_ms,
            -125
        );
        // Reopening does not donate the old adjustment to a third endpoint.
        assert_eq!(
            calibration_for(&dir.0, "third-speaker".into())
                .unwrap()
                .adjustment_ms,
            0
        );
        assert_eq!(fs::read(dir.0.join(SETTINGS_FILENAME)).unwrap(), legacy);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn existing_endpoint_value_wins_migration_and_corrupt_files_are_preserved() {
        let dir = Directory::new();
        fs::write(dir.0.join(SETTINGS_FILENAME), br#"{"adjustment_ms":-120}"#).unwrap();
        fs::write(
            dir.0.join(CALIBRATION_FILENAME),
            br#"{"outputs_ms":{"speaker":40}}"#,
        )
        .unwrap();
        assert_eq!(
            calibration_for(&dir.0, "speaker".into())
                .unwrap()
                .adjustment_ms,
            40
        );
        let corrupt = b"not-json";
        fs::write(dir.0.join(CALIBRATION_FILENAME), corrupt).unwrap();
        assert!(calibration_for(&dir.0, "speaker".into()).is_err());
        assert!(save_output(&dir.0, "speaker", "speaker", 0).is_err());
        assert_eq!(fs::read(dir.0.join(CALIBRATION_FILENAME)).unwrap(), corrupt);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_save_does_not_apply_or_destroy_a_stored_value() {
        let dir = Directory::new();
        save_output(&dir.0, "speaker", "speaker", -80).unwrap();
        // A directory occupying the atomic temporary-file path deterministically
        // simulates a write failure, even when tests run as a privileged user.
        fs::create_dir(dir.0.join("macos-output-calibration.tmp")).unwrap();
        assert!(save_output(&dir.0, "speaker", "speaker", 160).is_err());
        assert_eq!(
            calibration_for(&dir.0, "speaker".into())
                .unwrap()
                .adjustment_ms,
            -80
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bridge_guards_the_current_applied_output_without_opening_audio() {
        let dir = Directory::new();
        let receiver = Receiver::new(dir.0.to_string_lossy().into()).unwrap();
        receiver.settings.lock().unwrap().output_device = "synthetic-a".into();
        let first = receiver.output_sync_calibration().unwrap();
        assert_eq!(first.output_device_id, "synthetic-a");
        receiver
            .set_output_sync_calibration(first.output_device_id, -500)
            .unwrap();
        receiver.settings.lock().unwrap().output_device = "synthetic-b".into();
        assert!(
            receiver
                .set_output_sync_calibration("synthetic-a".into(), 40)
                .is_err()
        );
        assert_eq!(receiver.sync_adjustment().unwrap(), 0);
        receiver.set_sync_adjustment(500).unwrap();
        assert_eq!(
            receiver.output_sync_calibration().unwrap().adjustment_ms,
            500
        );
        receiver.settings.lock().unwrap().output_device = "synthetic-a".into();
        assert_eq!(
            receiver.output_sync_calibration().unwrap().adjustment_ms,
            -500
        );
        receiver.set_sync_adjustment(0).unwrap();
    }
}
